import type { HealthResponse } from '../lib/types';

export interface PageProps {
  /** 顶栏「刷新」令牌：变化时页面立即静默刷新一次。 */
  refreshToken: number;
  /** 节点健康信息（版本、FFmpeg 检测），由外壳每 10 秒轮询一次。 */
  health: HealthResponse | null;
}
