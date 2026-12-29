"""Smoke-test a built hub using only synthetic inputs in disposable storage."""
import json
import os
from pathlib import Path
import plistlib
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time


def verify(binary, home):
    state = home / "state"
    env = {
        "HOME": str(home),
        "PATH": "/usr/bin:/bin",
        "TMPDIR": str(home),
        "AGENTHUB_HOME": str(state),
        "MEMCAGE_STATE_DIR": str(home / "runtime"),
        "MEMCAGE_CACHE_DIR": str(home / "cache"),
    }

    def hub(*args, cwd=home, event=None):
        event = event and json.dumps(event).encode()
        return subprocess.check_output([binary, *args], cwd=cwd, env=env, input=event)

    print(hub("--version").decode().strip())
    assert json.loads(hub("doctor", "--json"))["ok"]
    assert not state.exists()
    hub("init", "--write", "preview")
    agent = home / "preview/agenthub.launchd.plist"
    if sys.platform == "darwin":
        subprocess.run(["/usr/bin/plutil", "-lint", agent], check=True)
    plist = plistlib.loads(agent.read_bytes())
    assert plist["ProgramArguments"] == [str(binary), "daemon", "--quiet"]
    assert not (home / "Library/LaunchAgents").exists()

    assert hub("hook", "SessionStart") == b""
    assert not state.exists()
    inside, outside = home / "project/src/deep", home / "elsewhere"
    inside.mkdir(parents=True)
    outside.mkdir()
    git = ["git", "-c", "init.defaultBranch=main", "init", "-q", str(home / "project")]
    subprocess.run(git, check=True, env=env)
    for n in range(8):
        event = {"session_id": f"item-{n}", "tool_name": "Edit", "summary": "notes " * 30}
        hub("hook", "PostToolUse", cwd=home / "project", event=event)
    assert hub("hook", "SessionStart", cwd=outside) == b""
    context = hub("hook", "SessionStart", "--all-projects", cwd=outside)
    assert context.count(b"item-") == 6 and len(context) <= 1200
    for args in [(), ("--format", "gemini-json")]:
        samples = []
        for _ in range(101):
            start = time.perf_counter_ns()
            response = hub("hook", "SessionStart", *args, cwd=inside)
            samples.append((time.perf_counter_ns() - start) / 1e6)
            if args:
                obj = json.loads(response)
                response = obj["hookSpecificOutput"]["additionalContext"].encode()
            assert response == context
        samples = sorted(samples[1:])
        print(f"SessionStart {args[-1] if args else 'plain'} n=100 "
              f"p50={statistics.median(samples):.3f} ms p95={samples[94]:.3f} ms")

    logs = home / ".claude/projects/fixture"
    logs.mkdir(parents=True)
    for age in (1, 10):
        path = logs / f"age-{age}.jsonl"
        usage = {"input_tokens": age, "output_tokens": age + 1}
        path.write_text(json.dumps({"sessionId": "demo", "message": {"usage": usage}}) + "\n")
        stamp = time.time() - age * 86400
        os.utime(path, (stamp, stamp))

    vendor = home / ".local/share/opencode/opencode.db"
    vendor.parent.mkdir(parents=True)
    db = sqlite3.connect(vendor)
    try:
        db.executescript("""
            PRAGMA journal_mode=WAL;
            PRAGMA wal_autocheckpoint=0;
            CREATE TABLE message(session_id TEXT,data TEXT);
            PRAGMA wal_checkpoint(TRUNCATE);
            INSERT INTO message VALUES('session','{"tokens":{"input":5}}');
        """)
        files = list(vendor.parent.iterdir())
        before = {p: p.read_bytes() for p in files}
        assert before[Path(str(vendor) + "-wal")]
        hub("daemon", "--once", "--quiet")
        assert before == {p: p.read_bytes() for p in vendor.parent.iterdir()}
        stats = json.loads(hub("stats"))
        rows = {row["origin"]: row for row in stats["by_source"]}
        assert rows["claude"]["tokens_in"] == 1
        assert rows["claude"]["tokens_out"] == 2
        assert rows["opencode"]["tokens_in"] == 5
        before = hub("export", "--include-blobs")
        report = json.loads(hub("gc", "--pack", "--vacuum"))
        assert report["pack"]["requested"] and report["vacuum"]["requested"]
        assert not [p for p in (state / "blobs").rglob("*") if p.is_file()]
        assert hub("export", "--include-blobs") == before
        assert json.loads(hub("doctor", "--json"))["ok"]
        print("Verified recent history, committed WAL visibility, packing and vacuum")
    finally:
        db.close()


if __name__ == "__main__":
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="hub-verify-") as root:
        verify(Path(sys.argv[1]).resolve(strict=True), Path(root).resolve())
