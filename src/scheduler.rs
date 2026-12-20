//! 多账号与多房间的调度。
//!
//! Recorder 要同时录多个直播间，而每个 B 站账号的连接数受风控限制，所以需要
//! 把「房间」分配给「账号」，并保证：
//!
//! 1. 同一账号的连接数不超过上限（默认 3，B 站未公开具体阈值，取保守值）
//! 2. 账号失效（Cookie 过期/被踢）时，它负责的房间要能迁移到别的账号
//! 3. 房间之间的失败互相隔离：一个房间重连不影响其它房间
//!
//! # 调度策略
//!
//! 采用**最小负载优先**（least-loaded）而非轮询：
//!
//! - 每个房间固定绑一个账号，直到该账号失效才迁移。固定绑定让 B 站的
//!   「同账号同房间」行为保持一致，避免频繁换账号触发风控。
//! - 分配时选当前连接数最少的可用账号；平局时按 uid 升序，保证结果可复现。
//! - 账号失效时，它名下的房间全部标记为待迁移，由调度器重新分配。
//!
//! 相比轮询的优点：某个账号连接数已满时不会继续往上堆；账号掉线时能立刻
//! 把负载挪走，而不是等轮询到它。

use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 单个 B 站账号同时可连的房间数上限。
///
/// B 站没有公开这个阈值。社区实践里同类工具常取 2~5；这里取 3 作为默认，
/// 可用 [`AccountPool::with_capacity`] 覆盖。
pub const DEFAULT_ACCOUNT_CAPACITY: usize = 3;

/// 一个 B 站账号。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    /// 账号 uid（登录后由 nav 接口确认，这里的值仅用于日志与配置校验）
    pub uid: u64,
    /// Cookie 文件路径。文件内容在启动时读取，不在结构体里存明文。
    pub cookie_file: PathBuf,
}

impl Account {
    pub fn load_cookie(&self) -> Result<String> {
        let raw = std::fs::read_to_string(&self.cookie_file)
            .with_context(|| format!("读取 Cookie 文件失败：{}", self.cookie_file.display()))?;
        let raw = raw.trim().to_string();
        ensure!(
            !raw.is_empty(),
            "Cookie 文件为空：{}",
            self.cookie_file.display()
        );
        Ok(raw)
    }
}

/// 房间与账号的绑定表。
pub struct Scheduler {
    /// 每个账号的容量
    capacity: usize,
    /// 房间 → 账号 uid 的固定绑定
    assignments: HashMap<u64, u64>,
    /// 账号 uid → 当前已分配的房间
    load: BTreeMap<u64, Vec<u64>>,
    /// 账号 uid → 健康状态
    health: HashMap<u64, Health>,
}

/// 账号健康状态。
///
/// `-352` 这类风控往往是临时的，永久判死会让账号再也回不来；`-101`
/// （未登录）才是真的需要重新扫码。分三态是为了在「别浪费一个还能用的号」
/// 与「别拿过期 Cookie 反复撞墙」之间取得平衡。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    Healthy,
    /// 风控冷却中：到点自动恢复。冷却期内不分配新房间。
    Cooling {
        until: std::time::Instant,
        reason: String,
    },
    /// Cookie 失效，只能人工重新登录。
    Dead {
        reason: String,
    },
}

impl Scheduler {
    pub fn new(accounts: &[Account], capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            assignments: HashMap::new(),
            load: accounts.iter().map(|a| (a.uid, Vec::new())).collect(),
            health: accounts.iter().map(|a| (a.uid, Health::Healthy)).collect(),
        }
    }

    /// 给房间分配账号。房间已绑定且账号仍健康时保持原绑定。
    ///
    /// 返回 `None` 表示所有账号都已满或失效——调用方应把该房间标记为等待。
    pub fn assign(&mut self, room: u64) -> Option<u64> {
        // 已有绑定且账号健康、未超容：直接复用，避免无谓迁移。
        if let Some(uid) = self.assignments.get(&room).copied() {
            if self.is_available(uid) {
                return Some(uid);
            }
            // 账号失效或超容：解绑后重新分配。
            self.unassign(room);
        }

        let uid = self.pick_account()?;
        self.assignments.insert(room, uid);
        self.load.entry(uid).or_default().push(room);
        Some(uid)
    }

    /// 选当前负载最轻的健康账号；平局取 uid 最小。
    fn pick_account(&self) -> Option<u64> {
        self.load
            .iter()
            .filter(|(uid, rooms)| self.is_healthy_now(**uid) && rooms.len() < self.capacity)
            .min_by_key(|(uid, rooms)| (rooms.len(), **uid))
            .map(|(uid, _)| *uid)
    }

    /// 是否当前可用：健康，或冷却期已过。
    fn is_healthy_now(&self, uid: u64) -> bool {
        match self.health.get(&uid) {
            Some(Health::Healthy) => true,
            // 冷却到点自动恢复：这里只是判读，不改状态（&self）。
            Some(Health::Cooling { until, .. }) => std::time::Instant::now() >= *until,
            Some(Health::Dead { .. }) | None => false,
        }
    }

    fn is_available(&self, uid: u64) -> bool {
        self.is_healthy_now(uid) && self.load.get(&uid).map_or(0, Vec::len) <= self.capacity
    }

    /// 解除某个房间的绑定（不动账号健康状态）。
    ///
    /// 房间任务被停掉、房间被删除或禁用时调用：绑定表必须和「实际在跑的任务」
    /// 一致，否则槽位会被一个已经不存在的任务一直占着。
    pub fn unassign(&mut self, room: u64) {
        if let Some(uid) = self.assignments.remove(&room) {
            if let Some(rooms) = self.load.get_mut(&uid) {
                rooms.retain(|r| *r != room);
            }
        }
    }

    /// 标记账号失效，交出它名下的房间。
    ///
    /// `retry_after` 为 `Some(时长)` 表示临时风控（冷却后自动恢复），
    /// `None` 表示 Cookie 已失效（只能人工重新登录）。
    pub fn mark_unhealthy(
        &mut self,
        uid: u64,
        reason: String,
        retry_after: Option<Duration>,
    ) -> Vec<u64> {
        let health = match retry_after {
            Some(after) => Health::Cooling {
                until: std::time::Instant::now() + after,
                reason,
            },
            None => Health::Dead { reason },
        };
        self.health.insert(uid, health);
        let orphans = self
            .load
            .get_mut(&uid)
            .map(std::mem::take)
            .unwrap_or_default();
        for room in &orphans {
            self.assignments.remove(room);
        }
        orphans
    }

    /// 把账号恢复为健康（重新登录成功、或冷却期已过）。
    pub fn mark_healthy(&mut self, uid: u64) {
        if self.health.contains_key(&uid) {
            self.health.insert(uid, Health::Healthy);
        }
    }

    /// 某个账号当前状态（供日志与状态查询）。
    pub fn health(&self, uid: u64) -> Option<&Health> {
        self.health.get(&uid)
    }

    /// 某账号当前负责的房间。
    pub fn rooms_of(&self, uid: u64) -> &[u64] {
        self.load.get(&uid).map(Vec::as_slice).unwrap_or(&[])
    }

    /// 房间当前绑定在哪个账号上。
    pub fn assignment_of(&self, room: u64) -> Option<u64> {
        self.assignments.get(&room).copied()
    }

    // ------------------------------------------------------------------
    // 只读快照与热更新：供常驻运行时在不重启的情况下调整账号与容量
    // ------------------------------------------------------------------

    /// 每个账号的容量上限。
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 调整容量（至少为 1）。
    ///
    /// 调小不会踢掉已经在录的房间——它们绑定不动，只是不再接新房间；
    /// 调大后下一次 `assign` 就能把等待队列里的房间分出去。
    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity.max(1);
    }

    /// 注册一个新账号（例如控制台里刚扫码登录成功）。
    ///
    /// 已经存在时不做任何事：不会重置它的健康状态，也不会动它名下的房间。
    pub fn add_account(&mut self, uid: u64) {
        self.load.entry(uid).or_default();
        self.health.entry(uid).or_insert(Health::Healthy);
    }

    /// 移除账号，返回它名下需要迁走的房间。
    ///
    /// 与 [`Self::mark_unhealthy`] 不同，这个账号之后不再参与分配（容量也一并收回）。
    pub fn remove_account(&mut self, uid: u64) -> Vec<u64> {
        let orphans = self.load.remove(&uid).unwrap_or_default();
        for room in &orphans {
            self.assignments.remove(room);
        }
        self.health.remove(&uid);
        orphans
    }

    /// 所有账号的健康状态快照（按 uid 升序）。
    pub fn health_snapshot(&self) -> BTreeMap<u64, Health> {
        self.health
            .iter()
            .map(|(uid, health)| (*uid, health.clone()))
            .collect()
    }

    /// 所有房间 → 账号的绑定快照（按房间号升序）。
    pub fn assignments_snapshot(&self) -> BTreeMap<u64, u64> {
        self.assignments
            .iter()
            .map(|(room, uid)| (*room, *uid))
            .collect()
    }

    /// 把房间重新绑回指定账号。
    ///
    /// 用于调度器重建后恢复原有绑定（房间尽量固定在一个账号上，避免频繁换号
    /// 触发风控）。只有该账号存在、当前可用且还有空位时才成功，返回是否绑定上了。
    pub fn restore_assignment(&mut self, room: u64, uid: u64) -> bool {
        if !self.is_healthy_now(uid) {
            return false;
        }
        // 房间本来就挂在这个账号上时，重绑不会增加它的负载。
        let already_here = self.assignment_of(room) == Some(uid);
        let load = self.load.get(&uid).map_or(0, Vec::len);
        if !already_here && load >= self.capacity {
            return false;
        }
        self.unassign(room);
        self.assignments.insert(room, uid);
        self.load.entry(uid).or_default().push(room);
        true
    }

    /// 未分配的房间（所有账号都满或失效时会出现）。
    pub fn unassigned(&self, rooms: &[u64]) -> Vec<u64> {
        rooms
            .iter()
            .copied()
            .filter(|room| !self.assignments.contains_key(room))
            .collect()
    }
}

/// `--config` 配置文件的内容。`capacity` 为文件里写的单账号容量，没写就是 `None`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigFile {
    pub capacity: Option<usize>,
    pub accounts: Vec<Account>,
    pub rooms: Vec<u64>,
}

/// 从配置文件加载房间与账号清单。
///
/// 配置格式（TOML）：
///
/// ```toml
/// # 可选，默认 3
/// account_capacity = 2
///
/// [[accounts]]
/// uid = 1221090325
/// cookie_file = "cookies/account-a.txt"
///
/// [[rooms]]
/// room_id = 1819198003
/// ```
pub fn load_config(path: &Path) -> Result<(Vec<Account>, Vec<u64>, usize)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("读取配置失败：{}", path.display()))?;
    parse_config(&text, path.parent().unwrap_or_else(|| Path::new(".")))
}

/// 宽松地读取配置文件：账号与房间都允许缺省，由调用方决定要不要报错。
///
/// `capture --config` 要求两边都齐全（见 [`load_config`]）；`serve --config` 只是
/// 导入，只有房间、没有账号的配置文件也应当能用——账号可以稍后在控制台里加。
pub fn read_config(path: &Path) -> Result<ConfigFile> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("读取配置失败：{}", path.display()))?;
    parse_config_file(&text, path.parent().unwrap_or_else(|| Path::new(".")))
}

fn parse_config_file(text: &str, base: &Path) -> Result<ConfigFile> {
    let value: toml::Value = toml::from_str(text).context("配置不是合法 TOML")?;

    let capacity = value
        .get("account_capacity")
        .and_then(toml::Value::as_integer)
        .map(|v| v.max(1) as usize);

    let mut accounts = Vec::new();
    if let Some(items) = value.get("accounts").and_then(toml::Value::as_array) {
        for item in items {
            let uid = item
                .get("uid")
                .and_then(toml::Value::as_integer)
                .context("账号缺少 uid")? as u64;
            let cookie_file = item
                .get("cookie_file")
                .and_then(toml::Value::as_str)
                .context("账号缺少 cookie_file")?;
            // 相对路径按配置文件所在目录解析，方便把配置和 Cookie 放一起。
            let path = base.join(cookie_file);
            accounts.push(Account {
                uid,
                cookie_file: path,
            });
        }
    }

    let mut rooms = Vec::new();
    if let Some(items) = value.get("rooms").and_then(toml::Value::as_array) {
        for item in items {
            let room_id = item
                .get("room_id")
                .and_then(toml::Value::as_integer)
                .context("房间缺少 room_id")?;
            ensure!(room_id > 0, "room_id 必须是正整数");
            rooms.push(room_id as u64);
        }
    }

    rooms.sort_unstable();
    rooms.dedup();
    Ok(ConfigFile {
        capacity,
        accounts,
        rooms,
    })
}

fn parse_config(text: &str, base: &Path) -> Result<(Vec<Account>, Vec<u64>, usize)> {
    let config = parse_config_file(text, base)?;
    ensure!(!config.accounts.is_empty(), "配置里至少要有一个账号");
    ensure!(!config.rooms.is_empty(), "配置里至少要有一个房间");
    Ok((
        config.accounts,
        config.rooms,
        config.capacity.unwrap_or(DEFAULT_ACCOUNT_CAPACITY),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accounts(uids: &[u64]) -> Vec<Account> {
        uids.iter()
            .map(|uid| Account {
                uid: *uid,
                cookie_file: PathBuf::from(format!("{uid}.txt")),
            })
            .collect()
    }

    #[test]
    fn assigns_least_loaded_account() {
        // 两个账号、容量 1：房间应平均分给两个账号，而不是都堆给第一个。
        let acc = accounts(&[1, 2]);
        let mut s = Scheduler::new(&acc, 1);
        assert_eq!(s.assign(100), Some(1));
        assert_eq!(s.assign(101), Some(2));
        // 容量已满，第三个房间分不出去
        assert_eq!(s.assign(102), None);
        assert_eq!(s.unassigned(&[100, 101, 102]), vec![102]);
    }

    #[test]
    fn keeps_existing_assignment() {
        let acc = accounts(&[1, 2]);
        let mut s = Scheduler::new(&acc, 2);
        assert_eq!(s.assign(100), Some(1));
        // 再次分配同一房间应保持原绑定，不迁移
        assert_eq!(s.assign(100), Some(1));
        assert_eq!(s.rooms_of(1), &[100]);
    }

    #[test]
    fn migrates_rooms_when_account_dies() {
        let acc = accounts(&[1, 2]);
        // 容量 1：两个房间各占一个账号。
        let mut s = Scheduler::new(&acc, 1);
        assert_eq!(s.assign(100), Some(1));
        assert_eq!(s.assign(101), Some(2));

        // 账号 1 失效：它名下的 100 应被交出。
        let orphans = s.mark_unhealthy(1, "test".into(), None);
        assert_eq!(orphans, vec![100]);
        assert!(!s.assignments.contains_key(&100));

        // 100 应能迁到还活着的账号 2（容量 1 已满，先扩容才能接）。
        assert_eq!(s.assign(100), None);
        let mut s = Scheduler::new(&acc, 2);
        s.assign(100);
        s.assign(101);
        s.mark_unhealthy(1, "test".into(), None);
        assert_eq!(s.assign(100), Some(2));
        assert_eq!(s.assign(101), Some(2));
        assert_eq!(s.rooms_of(2).len(), 2);
    }

    #[test]
    fn unhealthy_account_is_never_picked() {
        let acc = accounts(&[1, 2]);
        let mut s = Scheduler::new(&acc, 5);
        s.mark_unhealthy(1, "test".into(), None);
        for room in 100..104 {
            assert_eq!(s.assign(room), Some(2));
        }
    }

    #[test]
    fn all_accounts_dead_leaves_rooms_unassigned() {
        let acc = accounts(&[1]);
        let mut s = Scheduler::new(&acc, 5);
        s.mark_unhealthy(1, "test".into(), None);
        assert_eq!(s.assign(100), None);
        assert_eq!(s.unassigned(&[100]), vec![100]);
    }

    #[test]
    fn parses_config_with_relative_cookie_paths() {
        let text = r#"
account_capacity = 2

[[accounts]]
uid = 42
cookie_file = "cookies/a.txt"

[[accounts]]
uid = 43
cookie_file = "cookies/b.txt"

[[rooms]]
room_id = 900
[[rooms]]
room_id = 100
[[rooms]]
room_id = 900
"#;
        let (accounts, rooms, capacity) = parse_config(text, Path::new("/base")).unwrap();
        assert_eq!(capacity, 2);
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].cookie_file, Path::new("/base/cookies/a.txt"));
        // 房间去重并排序
        assert_eq!(rooms, vec![100, 900]);
    }

    #[test]
    fn rejects_empty_accounts_or_rooms() {
        let no_accounts = r#"
[[rooms]]
room_id = 100
"#;
        assert!(parse_config(no_accounts, Path::new(".")).is_err());

        let no_rooms = r#"
[[accounts]]
uid = 1
cookie_file = "a.txt"
"#;
        assert!(parse_config(no_rooms, Path::new(".")).is_err());
    }

    /// `serve --config` 只是导入：只有房间的配置也合法。
    #[test]
    fn read_config_tolerates_missing_sections() {
        let rooms_only = parse_config_file(
            r#"
account_capacity = 0
[[rooms]]
room_id = 300
[[rooms]]
room_id = 100
"#,
            Path::new("/base"),
        )
        .unwrap();
        assert_eq!(rooms_only.capacity, Some(1));
        assert!(rooms_only.accounts.is_empty());
        assert_eq!(rooms_only.rooms, vec![100, 300]);

        let empty = parse_config_file("", Path::new(".")).unwrap();
        assert_eq!(empty, ConfigFile::default());
    }

    #[test]
    fn capacity_can_change_at_runtime_without_kicking_rooms() {
        let acc = accounts(&[1]);
        let mut s = Scheduler::new(&acc, 2);
        assert_eq!(s.capacity(), 2);
        assert_eq!(s.assign(100), Some(1));
        assert_eq!(s.assign(101), Some(1));
        // 调小：已绑定的房间不动，只是不再接新房间。
        s.set_capacity(1);
        assert_eq!(s.capacity(), 1);
        assert_eq!(s.rooms_of(1), &[100, 101]);
        assert_eq!(s.assign(102), None);
        // 调大：等待的房间立刻能分出去。
        s.set_capacity(3);
        assert_eq!(s.assign(102), Some(1));
        // 容量 0 会被抬到 1，避免所有房间都分不出去。
        s.set_capacity(0);
        assert_eq!(s.capacity(), 1);
    }

    #[test]
    fn accounts_can_be_added_and_removed_at_runtime() {
        let acc = accounts(&[1]);
        let mut s = Scheduler::new(&acc, 1);
        assert_eq!(s.assign(100), Some(1));
        assert_eq!(s.assign(101), None);

        // 新账号加入：等待的房间分过去。
        s.add_account(2);
        assert_eq!(s.assign(101), Some(2));
        // 重复添加不重置健康状态与绑定。
        s.mark_unhealthy(2, "风控".into(), None);
        s.add_account(2);
        assert_eq!(s.assign(102), None);
        assert!(s.rooms_of(2).is_empty());

        // 移除账号 1：交出它的房间，容量一并收回。
        assert_eq!(s.remove_account(1), vec![100]);
        assert_eq!(s.health(1), None);
        assert_eq!(s.assignments_snapshot().get(&100), None);
        // 移除不存在的账号不报错。
        assert!(s.remove_account(9).is_empty());
    }

    #[test]
    fn mark_healthy_only_touches_known_accounts() {
        let acc = accounts(&[1, 2]);
        let mut s = Scheduler::new(&acc, 1);
        s.mark_unhealthy(1, "过期".into(), None);
        assert!(matches!(s.health(1), Some(Health::Dead { .. })));
        s.mark_healthy(1);
        assert_eq!(s.health(1), Some(&Health::Healthy));
        // 不存在的账号不会被凭空创建。
        s.mark_healthy(7);
        assert_eq!(s.health(7), None);
        assert_eq!(s.health_snapshot().len(), 2);
    }

    #[test]
    fn snapshots_are_sorted_and_independent_of_internal_maps() {
        let acc = accounts(&[2, 1]);
        let mut s = Scheduler::new(&acc, 5);
        // 平局取 uid 最小的：300 给 1；之后 2 负载更轻，100 给 2。
        s.assign(300);
        s.assign(100);
        assert_eq!(
            s.health_snapshot().keys().copied().collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            s.assignments_snapshot().into_iter().collect::<Vec<_>>(),
            vec![(100, 2), (300, 1)]
        );
        assert_eq!(s.assignment_of(100), Some(2));
        assert_eq!(s.assignment_of(999), None);
    }

    #[test]
    fn restore_assignment_rebinds_only_when_the_account_can_take_it() {
        let acc = accounts(&[1, 2]);
        let mut s = Scheduler::new(&acc, 1);
        assert!(s.restore_assignment(100, 2));
        assert_eq!(s.assignments_snapshot().get(&100), Some(&2));
        // 对同一房间重复恢复是幂等的。
        assert!(s.restore_assignment(100, 2));
        assert_eq!(s.rooms_of(2), &[100]);

        // 账号 2 已满：另一个房间不能硬塞进去。
        assert!(!s.restore_assignment(101, 2));
        assert_eq!(s.assignment_of(101), None);
        // 账号已失效：不能恢复。
        s.mark_unhealthy(1, "过期".into(), None);
        assert!(!s.restore_assignment(101, 1));
        // 不存在的账号：不能恢复。
        assert!(!s.restore_assignment(101, 9));
        // 换绑：房间从原账号名下移走，不会两边各占一份。
        assert!(s.restore_assignment(100, 2));
        assert!(s.rooms_of(1).is_empty());
    }

    #[test]
    fn unassign_frees_the_slot_without_touching_health() {
        let acc = accounts(&[1]);
        let mut s = Scheduler::new(&acc, 1);
        assert_eq!(s.assign(100), Some(1));
        s.unassign(100);
        assert!(s.rooms_of(1).is_empty());
        assert_eq!(s.assignment_of(100), None);
        assert_eq!(s.health(1), Some(&Health::Healthy));
        // 槽位腾出来了，下一个房间能分到同一个账号。
        assert_eq!(s.assign(101), Some(1));
        // 解绑一个从未分配的房间不报错。
        s.unassign(555);
    }
}
