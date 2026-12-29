"""Read one owned browser through the opt-in source on every consumer surface."""
from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import threading


def check_event_commands(cli, pid, edit, related, handshake):
    # Wait for each listener to confirm registration before moving focus.
    # Bound the line reads even if a launcher fails to answer.
    with subprocess.Popen(
        [str(cli), "events", "--pid", str(pid), "--backend", "ia2"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8",
    ) as listener:
        timer = threading.Timer(10, listener.kill)
        timer.start()
        try:
            ready = listener.stderr.readline()
            assert "Listening for events" in ready, ready
            edit.focus()
            # An editor can report a caret move before it gains focus.
            for line in listener.stdout:
                if "[focus_changed]" in line and edit.name in line:
                    break
            else:
                raise AssertionError("CLI stream ended without editor focus")
        finally:
            timer.cancel()
            listener.terminate()

    with subprocess.Popen(
        [str(cli), "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        text=True, encoding="utf-8",
    ) as server:
        timer = threading.Timer(10, server.kill)
        timer.start()
        try:
            def request(message):
                print(json.dumps(message), file=server.stdin, flush=True)
                if "id" in message:
                    reply = json.loads(server.stdout.readline())
                    assert reply.get("id") == message["id"], reply
                    return reply["result"]

            def call(name, **args):
                result = request({
                    "jsonrpc": "2.0", "id": name, "method": "tools/call",
                    "params": {"name": name, "arguments": args},
                })
                assert not result.get("isError"), result
                return result["structuredContent"]

            for message in handshake:
                request(message)
            started = call("events_start", pid=pid, backend="ia2", kinds=["focus_changed"])
            handle = started["subscription_id"]
            related.focus()
            poll = call("events_poll", subscription_id=handle, timeout_ms=5000)
            assert any(
                e["kind"] == "focus_changed" and e.get("target", {}).get("name") == related.name
                for e in poll["events"]
            ), poll
            call("events_stop", subscription_id=handle)
            server.stdin.close()
            assert server.wait(timeout=5) == 0
        finally:
            timer.cancel()
            if server.poll() is None:
                server.kill()


def main():
    pid = int(sys.argv[1])
    root = Path(__file__).resolve().parents[2]
    cli = root / "target/debug/xa11y.exe"
    os.environ["XA11Y_ACCESSIBILITY_SOURCE"] = "uia"
    import xa11y

    selector = 'text_field[name="IA2 editor"]'
    assert xa11y.capabilities().backend == "uia"
    assert xa11y.capabilities(backend="ia2").backend == "ia2"
    app = xa11y.App.by_pid(pid, timeout=5, backend="ia2")
    heading = app.locator('heading[name="IA2 heading"]').element()
    assert heading.heading_level == 2
    assert heading.capture(max_nodes=1).backend == "ia2"
    link = app.locator('link[name="embedded link"]').element()
    mixed = app.locator('group[name="IA2 mixed text"]').element().text()
    assert mixed.object_at(7).same_as(link)
    assert mixed.object_at(0) is None
    related = app.locator('button[name="IA2 label target"]').element()
    (labelled_by,) = related.relations(["labelled_by"])
    assert labelled_by.elements[0].name == "IA2 label target"
    edit = app.locator(selector).element()
    with app.subscribe(kinds=[xa11y.EventType.FOCUS_CHANGED]) as sub:
        related.focus()
        event = sub.wait_for(lambda e: e.target is not None and e.target.name == related.name)
        assert event.target.same_as(related)
    assert edit.raw["accessibility_backend"] == "ia2"
    assert edit.text().read(xa11y.TextRange(6, 8)) == "\U0001f600"
    table = app.locator('table[name="IA2 fixture table"]').element()
    assert table.cell_at(1, 1).cell.column_span == 2
    result = subprocess.run(
        [str(cli), "text", "read", selector, "--pid", str(pid), "--range", "6,8", "--backend", "ia2"],
        capture_output=True, text=True, encoding="utf-8", timeout=15, check=True,
    )
    assert json.loads(result.stdout)["text"] == "\U0001f600"
    result = subprocess.run(
        [str(cli), "text", "object-at", 'group[name="IA2 mixed text"]', "--pid", str(pid), "--offset", "7", "--backend", "ia2"],
        capture_output=True, text=True, encoding="utf-8", timeout=15, check=True,
    )
    assert json.loads(result.stdout)["object"]["name"] == "embedded link"
    messages = [
        {"jsonrpc": "2.0", "id": "init", "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": "read", "method": "tools/call", "params": {"name": "text", "arguments": {"pid": pid, "backend": "ia2", "selector": selector, "op": "read", "start": 6, "end": 8}}},
    ]
    result = subprocess.run(
        [str(cli), "mcp"], input="".join(json.dumps(m) + "\n" for m in messages),
        capture_output=True, text=True, encoding="utf-8", timeout=15, check=True,
    )
    response = next(json.loads(line) for line in result.stdout.splitlines() if json.loads(line).get("id") == "read")
    assert not response["result"].get("isError", False), response
    assert response["result"]["structuredContent"]["result"]["text"] == "\U0001f600"
    check_event_commands(cli, pid, edit, related, messages[:2])
    node = r"""
const assert = require('node:assert/strict');
const xa11y = require(process.argv[1]);
(async () => {
  assert.equal(xa11y.capabilities().backend, 'uia');
  const app = await xa11y.App.byPid(Number(process.argv[2]), { timeout: 5000, backend: 'ia2' });
  const heading = await app.locator('heading[name="IA2 heading"]').element();
  assert.equal(heading.headingLevel, 2);
  const mixed = await app.locator('group[name="IA2 mixed text"]').text();
  assert.equal((await mixed.objectAt(7)).name, 'embedded link');
  assert.equal(await mixed.objectAt(0), null);
  const edit = await app.locator('text_field[name="IA2 editor"]').element();
  const sub = await app.subscribe({ kinds: ['focusChanged'] });
  try {
    const focused = sub.waitForEvent('focusChanged', {
      predicate: e => e.target?.name === edit.name, timeout: 5000,
    });
    await edit.focus();
    assert.equal(await (await focused).target.sameAs(edit), true);
  } finally {
    sub.close();
  }
  assert.equal(edit.raw.accessibility_backend, 'ia2');
  assert.equal(await (await edit.text()).read({ start: 6, end: 8 }), '\u{1f600}');
  const table = await app.locator('table[name="IA2 fixture table"]').element();
  assert.equal((await table.cellAt(1, 1)).cell.columnSpan, 2);
})().catch(e => { console.error(e); process.exitCode = 1; });
"""
    subprocess.run(["node", "-e", node, str(root / "xa11y-js"), str(pid)], capture_output=True, text=True, encoding="utf-8", timeout=15, check=True)
    bad = dict(os.environ, XA11Y_ACCESSIBILITY_SOURCE="unknown")
    result = subprocess.run([str(cli), "apps"], env=bad, capture_output=True, text=True, encoding="utf-8", timeout=15)
    assert result.returncode != 0 and "XA11Y_ACCESSIBILITY_SOURCE" in result.stderr
    print(json.dumps({"python": True, "javascript": True, "cli": True, "mcp": True}))


if __name__ == "__main__":
    main()
