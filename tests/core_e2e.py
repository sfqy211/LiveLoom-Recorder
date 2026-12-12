"""Run two Recorder processes against a fresh PostgreSQL cluster and the real HTTP API."""

import argparse
from contextlib import closing, contextmanager
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
import uuid


ROOT = Path(__file__).resolve().parents[1]
START = 1_800_000_000_000
ROOM = dict(type="room", streamer_uid="71", room_id="88", streamer_name="归档验收",
            title="两台节点的文本时间轴", live_start_ms=START)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def binary(directory, name):
    filename = name + (".exe" if os.name == "nt" else "")
    path = directory / filename if directory else shutil.which(filename)
    if not path or not Path(path).is_file():
        raise RuntimeError(f"找不到 {filename}，请检查 README 的验收环境说明")
    return str(Path(path).resolve())


@contextmanager
def postgres(temp, pg_bin):
    initdb = binary(pg_bin, "initdb")
    pg_ctl = binary(pg_bin, "pg_ctl")
    data = temp / "pgdata"
    port = free_port()
    subprocess.run([initdb, "-D", str(data), "-U", "postgres", "-A", "trust",
                    "--no-locale", "-E", "UTF8"], check=True, stdout=subprocess.DEVNULL)
    options = f"-h 127.0.0.1 -p {port}"
    if os.name != "nt":
        options += " -k ''"
    subprocess.run([pg_ctl, "-D", str(data), "-o", options, "-l", str(temp / "pg.log"),
                    "-w", "start"], check=True)
    try:
        yield f"postgres://postgres@127.0.0.1:{port}/postgres?sslmode=disable"
    finally:
        subprocess.run([pg_ctl, "-D", str(data), "-m", "fast", "-w", "stop"], check=True)


def api_request(url, *, body=None, token=None, method=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    data = json.dumps(body).encode() if body is not None else None
    return Request(url, data, headers, method=method)


def request(url, *, body=None, token=None, method=None):
    try:
        with urlopen(api_request(url, body=body, token=token, method=method), timeout=10) as response:
            return response.status
    except HTTPError as error:
        return error.code


def issue_node(api, admin_token, name):
    with urlopen(api_request(f"{api}/nodes", body={"name": name}, token=admin_token),
                 timeout=10) as response:
        assert response.status == 201
        assert response.headers["Cache-Control"] == "no-store"
        return json.load(response)


@contextmanager
def service(executable, env, base):
    process = subprocess.Popen([executable], env=env)
    try:
        for _ in range(100):
            if process.poll() is not None:
                raise RuntimeError(f"API exited with status {process.returncode}")
            try:
                if request(f"{base}/health") == 200:
                    break
            except (URLError, TimeoutError):
                pass
            time.sleep(0.1)
        else:
            raise RuntimeError("API startup timed out")
        yield
    finally:
        process.terminate()
        process.wait(timeout=15)


def tick(kind, offset):
    return {"type": kind, "at_ms": START + offset}


def message(offset, dmid, text):
    """构造一条 DANMU_MSG。dmid 落在 info[0][5]，共享解析器直接用它当事件 id。"""
    stamp = START + offset
    header = [0, 1, 25, 16777215, stamp, dmid] + [0] * 9
    return dict(tick("command", offset), command={
        "cmd": "DANMU_MSG", "info": [header, text, [42, "验收观众"]]
    })


def fixture(path, observations):
    path.write_text("".join(json.dumps(row) + "\n" for row in observations), encoding="utf-8")
    return str(path)


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def exercise(temp, db_url, bin_dir):
    recorder = binary(bin_dir, "liveloom-recorder")
    backend = binary(bin_dir, "liveloom-web")
    port = free_port()
    base = f"http://127.0.0.1:{port}"
    public = temp / "archive"
    legacy_token, admin_token = secrets.token_hex(32), secrets.token_hex(32)
    env = dict(os.environ, DATABASE_URL=db_url, LIVELOOM_NODE_TOKEN=legacy_token,
               LIVELOOM_ADMIN_TOKEN=admin_token, LIVELOOM_BIND=f"127.0.0.1:{port}",
               LIVELOOM_PUBLIC_DIR=str(public))
    credentials = {}

    def node(name, *args, check=True):
        node_env = dict(env, LIVELOOM_NODE_TOKEN=credentials.get(name, legacy_token))
        return subprocess.run([recorder, "--state", str(temp / name), *args],
                              env=node_env, check=check, capture_output=True, encoding="utf-8")

    def replay(name, observations):
        node(name, "replay", "--input", fixture(temp / f"{name}.jsonl", observations))

    shared = message(8137, 900_000_001, "双节点同时收到")
    replay("node-a", [ROOM, tick("connected", 0), shared, tick("heartbeat", 10000),
                      {"type": "disconnected"}, tick("connected", 30000),
                      message(32001, 900_000_002, "重连后的记录"), tick("heartbeat", 40000)])
    replay("node-b", [ROOM, tick("connected", 5000), shared,
                      message(8137, 900_000_003, "相同毫秒的另一条"), tick("heartbeat", 20000)])
    replay("uncertain", [dict(ROOM, live_start_ms=None), tick("connected", 0), shared,
                         tick("heartbeat", 10000)])
    replay("reopened", [ROOM, tick("connected", 0),
                        dict(tick("command", 100), command={"cmd": "PREPARING"}),
                        dict(tick("command", 200), command={"cmd": "LIVE", "live_time": START}),
                        shared, tick("heartbeat", 10000)])
    for name in ("uncertain", "reopened"):
        assert json.loads(node(name, "status").stdout)["unresolved_observations"] > 0

    assert node("node-a", "flush", "--server", base, check=False).returncode != 0
    assert json.loads(node("node-a", "status").stdout)["pending_batches"] > 0
    node_a = temp / "node-a" / "archive.sqlite3"
    with closing(sqlite3.connect(node_a)) as db:
        pending_id, pending_body = db.execute("SELECT id, body FROM outbox WHERE sent=0").fetchone()
    assert json.loads(pending_body)["batch_id"] == pending_id
    index = public / "index.json"
    sid = str(uuid.uuid5(uuid.NAMESPACE_URL, f"bilibili:71:{START}:0"))
    path = public / "sessions" / f"{sid}.json"
    api = f"{base}/api/v1"

    with service(backend, env, base):
        issued_a = issue_node(api, admin_token, "节点 A")
        issued_b = issue_node(api, admin_token, "节点 B")
        token_a = issued_a["token"]
        token_b = issued_b["token"]
        assert token_a != token_b
        credentials.update({"node-a": token_a, "node-b": token_b, "uncertain": token_b,
                            "reopened": token_b, "next-session": token_b})
        for name in ("node-b", "node-a", "uncertain", "reopened"):
            node(name, "flush", "--server", base)
        with closing(sqlite3.connect(node_a)) as db:
            assert db.execute("SELECT body, sent FROM outbox WHERE id=?", (pending_id,)).fetchone() == (pending_body, 1)
        assert [s["session_id"] for s in read_json(index)["sessions"]] == [sid]
        detail = read_json(path)
        assert detail["event_count"] == 3
        # 归档事件是共享内核的 DanmakuEvent：时间是秒，正文在 content。
        assert [e["timestamp"] * 1000 for e in detail["events"]] == [START+8137, START+8137, START+32001]
        assert {e["content"] for e in detail["events"]} == {"双节点同时收到", "相同毫秒的另一条", "重连后的记录"}
        assert all(e["type"] == "danmaku" and e["roomId"] == 88 for e in detail["events"])
        # 归档只保留场次 ID 与 B 站事件时间：没有覆盖区间，也没有缺口。
        assert "coverage" not in detail and "gaps" not in detail
        assert detail["observed_until_ms"] == START + 32001

        batch = {k: v for k, v in ROOM.items() if k != "type"}
        batch.update(batch_id=str(uuid.uuid4()), events=detail["events"])
        url = f"{api}/batches"
        assert request(url, body=batch) == 401
        assert request(url, body=batch, token=legacy_token) == 401
        assert request(url, body=dict(batch, cookie="dummy"), token=token_a) in (400, 422)
        for _ in range(2):
            assert 200 <= request(url, body=batch, token=token_a) < 300
        conflicting = [dict(detail["events"][0], id="distinct-new-event"),
                       dict(detail["events"][1], content="冲突文本")]
        assert request(url, body=dict(batch, batch_id=str(uuid.uuid4()), events=conflicting),
                       token=token_a) == 409
        revocation = f"{api}/nodes/{issued_a['id']}"
        assert request(revocation, method="DELETE", token=token_b) == 401
        assert request(revocation, method="DELETE", token=admin_token) == 204
        assert request(url, body=batch, token=token_a) == 401
        assert request(url, body=batch, token=token_b) == 200
        assert read_json(path) == detail
        replay("node-a", [ROOM, tick("connected", 42_000),
                          message(42_001, 900_000_004, "待恢复上传"), tick("heartbeat", 43_000)])
        assert node("node-a", "flush", "--server", base, check=False).returncode != 0
        assert json.loads(node("node-a", "status").stdout)["pending_batches"] == 1
    assert read_json(path) == detail

    with service(backend, env, base):
        deletion = f"{api}/sessions/{sid}"
        assert read_json(path) == detail
        assert request(url, body=dict(batch, batch_id=str(uuid.uuid4())), token=token_a) == 401
        credentials["node-a"] = issue_node(api, admin_token, "节点 A")["token"]
        node("node-a", "flush", "--server", base)
        assert read_json(path)["event_count"] == 4
        assert json.loads(node("node-a", "status").stdout)["pending_batches"] == 0
        assert request(deletion, method="DELETE", token=token_b) in (401, 403)
        assert 200 <= request(deletion, method="DELETE", token=admin_token) < 300
        assert not path.exists() and read_json(index)["sessions"] == []
        for batch_id in (batch["batch_id"], str(uuid.uuid4())):
            assert request(url, body=dict(batch, batch_id=batch_id), token=token_b) == 410
    with service(backend, env, base):
        assert not path.exists() and read_json(index)["sessions"] == []
        next_start = START + 60_000
        replay("next-session", [
            dict(ROOM, live_start_ms=next_start),
            tick("connected", 60_000),
            message(60_100, 900_000_005, "同一主播的新场次"),
            tick("heartbeat", 70_000),
        ])
        node("next-session", "flush", "--server", base)
        new_id = str(uuid.uuid5(uuid.NAMESPACE_URL, f"bilibili:71:{next_start}:0"))
        assert [s["session_id"] for s in read_json(index)["sessions"]] == [new_id]
        assert not path.exists()
    print("PASS: isolated nodes, offline retry, credential revocation and replacement, merge, conflict, withdrawal and restart")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pg-bin", type=Path, help="directory containing initdb and pg_ctl")
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target" / "debug")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="liveloom-e2e-") as directory:
        temp = Path(directory)
        with postgres(temp, args.pg_bin) as database:
            exercise(temp, database, args.bin_dir)
