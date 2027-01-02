"""`xa11y mcp` — the Model Context Protocol server, over every CLI entry point.

The point of this suite is the *cross-launcher* claim. One Rust implementation
backs three launchers (the `xa11y` binary, the Python console script, the Node
bin), and every test here runs against each one that is built, so "MCP works
the same in Rust, Python, and JS" is verified rather than asserted.

Protocol shapes come from the MCP specification:
https://modelcontextprotocol.io/specification/2026-07-28

Framing rules the tests lean on: one JSON-RPC message per line, UTF-8, no
embedded newlines, and nothing on stdout that is not a protocol message.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path

import pytest

PROJECT_ROOT = Path(__file__).resolve().parent.parent.parent.parent
sys.path.insert(0, str(PROJECT_ROOT))

from tests.harness.launch import cli_entry_points  # noqa: E402

# The newest revision the server speaks, and one legacy revision. Kept in step
# with `MODERN_VERSION` / `LEGACY_VERSIONS` in xa11y/src/mcp/protocol.rs.
MODERN_VERSION = "2026-07-28"
LEGACY_VERSION = "2025-06-18"

PROTOCOL_VERSION_META = "io.modelcontextprotocol/protocolVersion"
SERVER_INFO_META = "io.modelcontextprotocol/serverInfo"


# ── Entry points ─────────────────────────────────────────────────────────────


def _available_entry_points() -> dict[str, list[str]]:
    found = {name: cmd for name, cmd in cli_entry_points().items() if cmd is not None}
    if not found:
        pytest.fail(
            "no xa11y CLI entry point is available. Build at least the Rust "
            "binary with `cargo build -p xa11y`."
        )
    return found


ENTRY_POINTS = _available_entry_points()


def test_every_entry_point_is_built_when_required():
    """CI must exercise all three launchers, not whichever happened to build.

    A missing launcher is an error rather than a skip: a cell that quietly
    tested one entry point is indistinguishable from one that tested three,
    which is the failure mode this suite exists to prevent.
    """
    if not os.environ.get("XA11Y_REQUIRE_ALL_CLI"):
        pytest.skip("XA11Y_REQUIRE_ALL_CLI is not set (local run)")
    missing = sorted(name for name, cmd in cli_entry_points().items() if cmd is None)
    assert not missing, (
        f"CLI entry points not built: {missing}. "
        "Build them with `cargo build -p xa11y`, `cargo xtask test-python`, "
        "and `cargo xtask test-js`."
    )


@pytest.fixture(params=sorted(ENTRY_POINTS), ids=sorted(ENTRY_POINTS))
def entry_point(request) -> list[str]:
    """One CLI launcher's command prefix. Every test runs once per launcher."""
    return ENTRY_POINTS[request.param]


# ── JSON-RPC over stdio ──────────────────────────────────────────────────────


class McpSession:
    """A live `xa11y mcp` subprocess, spoken to in newline-delimited JSON-RPC."""

    def __init__(self, command: list[str]):
        self._proc = subprocess.Popen(
            [*command, "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )

    def send_raw(self, line: str) -> None:
        assert self._proc.stdin is not None
        self._proc.stdin.write(line + "\n")
        self._proc.stdin.flush()

    def send(self, message: dict) -> None:
        self.send_raw(json.dumps(message))

    def recv(self) -> dict:
        assert self._proc.stdout is not None
        line = self._proc.stdout.readline()
        assert line, "server closed stdout without responding"
        assert line.endswith("\n"), "every message must be newline-terminated"
        return json.loads(line)

    def request(self, id_, method: str, params: dict | None = None) -> dict:
        message = {"jsonrpc": "2.0", "id": id_, "method": method}
        if params is not None:
            message["params"] = params
        self.send(message)
        response = self.recv()
        assert response["jsonrpc"] == "2.0"
        assert response["id"] == id_, "responses must echo the request id"
        return response

    def call_tool(self, name: str, arguments: dict | None = None, id_=99) -> dict:
        return self.request(
            id_, "tools/call", {"name": name, "arguments": arguments or {}}
        )

    def close(self, timeout: float = 10.0) -> int:
        """Close stdin and wait, which is the spec's graceful shutdown."""
        assert self._proc.stdin is not None
        self._proc.stdin.close()
        return self._proc.wait(timeout=timeout)

    def kill(self) -> None:
        if self._proc.poll() is None:
            self._proc.kill()
            self._proc.wait(timeout=10)


@pytest.fixture
def mcp(entry_point: list[str]):
    """A session with the legacy handshake already completed."""
    session = McpSession(entry_point)
    session.request(
        "init",
        "initialize",
        {"protocolVersion": LEGACY_VERSION, "capabilities": {}, "clientInfo": {"name": "pytest"}},
    )
    session.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    try:
        yield session
    finally:
        session.kill()


# ── Lifecycle ────────────────────────────────────────────────────────────────


def test_legacy_initialize_reports_identity_and_tool_capability(entry_point):
    session = McpSession(entry_point)
    try:
        result = session.request(
            1, "initialize", {"protocolVersion": LEGACY_VERSION, "capabilities": {}}
        )["result"]
        assert result["protocolVersion"] == LEGACY_VERSION, "must echo a version we speak"
        assert result["serverInfo"]["name"] == "xa11y"
        assert result["serverInfo"]["version"], "serverInfo must carry a version"
        assert "tools" in result["capabilities"]
        assert result["instructions"], "instructions guide the model's first move"
    finally:
        session.kill()


def test_modern_discover_needs_no_handshake(entry_point):
    session = McpSession(entry_point)
    try:
        result = session.request(
            "d1",
            "server/discover",
            {"_meta": {PROTOCOL_VERSION_META: MODERN_VERSION}},
        )["result"]
        assert result["resultType"] == "complete"
        assert result["supportedVersions"][0] == MODERN_VERSION
        assert LEGACY_VERSION in result["supportedVersions"], "dual-era server"
        assert result["_meta"][SERVER_INFO_META]["name"] == "xa11y"
    finally:
        session.kill()


def test_unknown_protocol_version_names_the_supported_ones(entry_point):
    session = McpSession(entry_point)
    try:
        error = session.request(
            1, "server/discover", {"_meta": {PROTOCOL_VERSION_META: "1900-01-01"}}
        )["error"]
        assert error["code"] == -32022
        assert error["data"]["requested"] == "1900-01-01"
        assert MODERN_VERSION in error["data"]["supported"]
    finally:
        session.kill()


def test_closing_stdin_exits_zero(entry_point):
    """The spec's only portable shutdown signal."""
    session = McpSession(entry_point)
    session.request(1, "ping")
    assert session.close() == 0


def test_ping_answers_empty(mcp):
    assert mcp.request(1, "ping")["result"] == {}


def test_notifications_are_not_answered(mcp):
    """A reply to a notification would desynchronize every later response."""
    mcp.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}})
    assert mcp.request(7, "ping")["id"] == 7, "next response must be the ping's"


def test_unknown_method_is_method_not_found(mcp):
    assert mcp.request(1, "sampling/createMessage")["error"]["code"] == -32601


# ── The agent guide: prompt, resource, and `xa11y guide` ────────────────────

GUIDE_URI = "xa11y://guide"


def _normalize(text: str) -> str:
    """Line endings only: a Windows checkout may embed the guide with CRLF."""
    return text.replace("\r\n", "\n")


def _cli_guide(entry_point: list[str]) -> str:
    result = _run(entry_point, "guide")
    assert result.returncode == 0, result.stderr
    assert result.stdout.startswith("# xa11y agent guide"), result.stdout[:80]
    return _normalize(result.stdout)


def test_both_eras_advertise_prompts_and_resources(entry_point):
    legacy = McpSession(entry_point)
    modern = McpSession(entry_point)
    try:
        caps = legacy.request(
            1, "initialize", {"protocolVersion": LEGACY_VERSION, "capabilities": {}}
        )["result"]["capabilities"]
        assert {"tools", "prompts", "resources"} <= caps.keys(), caps
        caps = modern.request(
            1, "server/discover", {"_meta": {PROTOCOL_VERSION_META: MODERN_VERSION}}
        )["result"]["capabilities"]
        assert {"tools", "prompts", "resources"} <= caps.keys(), caps
    finally:
        legacy.kill()
        modern.kill()


def test_the_guide_resource_is_what_xa11y_guide_prints(mcp, entry_point):
    """One text, three ways to reach it, from every launcher."""
    listed = mcp.request(1, "resources/list")["result"]["resources"]
    assert [r["uri"] for r in listed] == [GUIDE_URI]
    assert listed[0]["mimeType"] == "text/markdown"
    contents = mcp.request(2, "resources/read", {"uri": GUIDE_URI})["result"]["contents"]
    assert contents[0]["uri"] == GUIDE_URI
    assert _normalize(contents[0]["text"]) == _cli_guide(entry_point)


def test_the_guide_prompt_is_what_xa11y_guide_prints(mcp, entry_point):
    listed = mcp.request(1, "prompts/list")["result"]["prompts"]
    assert [p["name"] for p in listed] == ["guide"]
    result = mcp.request(2, "prompts/get", {"name": "guide"})["result"]
    message = result["messages"][0]
    assert message["role"] == "user"
    assert _normalize(message["content"]["text"]) == _cli_guide(entry_point)


def test_legacy_guide_results_carry_no_modern_fields(mcp):
    for i, (method, params) in enumerate(
        [
            ("resources/list", None),
            ("resources/read", {"uri": GUIDE_URI}),
            ("prompts/list", None),
            ("prompts/get", {"name": "guide"}),
        ]
    ):
        result = mcp.request(i, method, params)["result"]
        for key in ("resultType", "ttlMs", "cacheScope"):
            assert key not in result, (method, key)


def test_modern_guide_lists_and_reads_carry_the_caching_hints(entry_point):
    session = McpSession(entry_point)
    meta = {"_meta": {PROTOCOL_VERSION_META: MODERN_VERSION}}
    try:
        for i, (method, extra) in enumerate(
            [
                ("resources/list", {}),
                ("resources/templates/list", {}),
                ("resources/read", {"uri": GUIDE_URI}),
                ("prompts/list", {}),
            ]
        ):
            result = session.request(i, method, {**meta, **extra})["result"]
            assert result["resultType"] == "complete", method
            assert result["ttlMs"] >= 0, method
            assert result["cacheScope"] in {"public", "private"}, method
        got = session.request(9, "prompts/get", {**meta, "name": "guide"})["result"]
        assert got["resultType"] == "complete"
    finally:
        session.kill()


def test_an_unknown_resource_or_prompt_names_what_exists(mcp):
    error = mcp.request(1, "resources/read", {"uri": "xa11y://nope"})["error"]
    assert error["code"] == -32602
    assert error["data"]["available"] == [GUIDE_URI]
    error = mcp.request(2, "prompts/get", {"name": "nope"})["error"]
    assert error["code"] == -32602
    assert error["data"]["available"] == ["guide"]


def test_the_guide_prompt_refuses_arguments(mcp):
    """It declares none, so one sent anyway must not be silently ignored."""
    error = mcp.request(1, "prompts/get", {"name": "guide", "arguments": {"app": "x"}})
    assert error["error"]["code"] == -32602


def test_xa11y_guide_takes_no_arguments_from_every_launcher(entry_point):
    result = _run(entry_point, "guide", "--json")
    assert result.returncode == 2, result.stderr
    assert "usage error:" in result.stderr


# ── Framing ──────────────────────────────────────────────────────────────────


def test_malformed_line_costs_one_message_not_the_session(mcp):
    mcp.send_raw("{ not json at all")
    parse_error = mcp.recv()
    assert parse_error["error"]["code"] == -32700
    assert parse_error["id"] is None, "an unparsable message has no id"
    assert mcp.request(2, "ping")["result"] == {}, "session survives"


def test_responses_are_single_lines_of_valid_json(mcp):
    """stdout carries protocol messages only, one per line."""
    response = mcp.request(1, "tools/list")
    assert response["result"]["tools"], "tool list must not be empty"
    # `recv` already asserted one newline-terminated line parsed as JSON; a
    # tool list with eleven schemas is the largest thing this server writes,
    # so if anything were going to wrap, it would be this.


def test_stderr_is_not_protocol_and_does_not_corrupt_stdout(entry_point):
    session = McpSession(entry_point)
    try:
        session.request(1, "ping")
        # Deliberately provoke a tool failure, which logs nothing but proves
        # the response stream stays aligned after an error path.
        session.call_tool("find", {"selector": "button", "app": "NoSuchApp"}, id_=2)
        assert session.request(3, "ping")["result"] == {}
    finally:
        session.kill()


# ── Tools ────────────────────────────────────────────────────────────────────


def test_tools_list_is_complete_and_deterministic(mcp):
    first = [t["name"] for t in mcp.request(1, "tools/list")["result"]["tools"]]
    second = [t["name"] for t in mcp.request(2, "tools/list")["result"]["tools"]]
    assert first == second, "the spec asks for a deterministic order"
    assert first == [
        "apps",
        "capabilities",
        "shell",
        "windows",
        "enable_web_accessibility",
        "tree",
        "find",
        "action",
        "text",
        "table",
        "relations",
        "click",
        "move",
        "drag",
        "scroll",
        "key",
        "type",
        "screenshot",
        "events_start",
        "events_poll",
        "events_stop",
    ]


def test_every_tool_declares_a_usable_schema(mcp):
    for tool in mcp.request(1, "tools/list")["result"]["tools"]:
        name = tool["name"]
        assert tool["description"], f"{name} needs a description"
        schema = tool["inputSchema"]
        assert schema["type"] == "object", f"{name} inputSchema must be an object schema"
        assert 1 <= len(name) <= 128
        for required in schema.get("required", []):
            assert required in schema["properties"], (
                f"{name} requires {required!r} but does not declare it"
            )


def test_unknown_tool_is_a_protocol_error(mcp):
    """Not something a model can fix by adjusting arguments, so not isError."""
    response = mcp.call_tool("teleport", {})
    assert "result" not in response
    assert response["error"]["code"] == -32602


# ── Text and table ───────────────────────────────────────────────────────────
#
# Argument validation runs before the target is resolved, so these need no
# desktop: a model that sends a malformed call is told so without a lookup.


def _tools_by_name(mcp) -> dict:
    return {t["name"]: t for t in mcp.request(1, "tools/list")["result"]["tools"]}


def test_the_text_tool_states_its_offset_unit_and_operations(mcp):
    text = _tools_by_name(mcp)["text"]
    assert "UTF-16 code unit" in text["description"]
    props = text["inputSchema"]["properties"]
    assert props["op"]["enum"] == [
        "info",
        "read",
        "find",
        "range-at",
        "object-at",
        "lines",
        "bounds",
        "runs",
    ]
    assert props["unit"]["enum"] == ["character", "word", "line", "paragraph"]
    # `selector` and `ref` are alternatives, so only `op` is required.
    assert set(text["inputSchema"]["required"]) == {"op"}
    assert {"selector", "ref"} <= text["inputSchema"]["properties"].keys()


def test_the_table_tool_lists_its_lookups(mcp):
    table = _tools_by_name(mcp)["table"]
    assert table["inputSchema"]["properties"]["op"]["enum"] == [
        "cell-at",
        "column-headers",
        "row-headers",
        "column-header-cells",
        "row-header-cells",
        "selected-items",
    ]
    assert 'table_cell[row=\"2\"][column=\"0\"]' in table["description"]


def test_select_text_offsets_are_described_as_utf16_units(mcp):
    """Issue #646: the `value` description used to say character offsets."""
    value = _tools_by_name(mcp)["action"]["inputSchema"]["properties"]["value"]
    assert "UTF-16 code units" in value["description"]
    assert "character offsets" not in value["description"]


def test_select_text_takes_start_and_end_like_the_text_tool(mcp):
    """The `text` tool reports `start` / `end`; `action` takes the same."""
    props = _tools_by_name(mcp)["action"]["inputSchema"]["properties"]
    for key in ("start", "end"):
        assert props[key]["type"] == "integer", props[key]
        assert props[key]["minimum"] == 0, props[key]
        assert "UTF-16 code unit" in props[key]["description"], props[key]


@pytest.mark.parametrize(
    "arguments, needle",
    [
        ({"action": "press", "value": "x"}, '"value" applies only to set-value'),
        ({"action": "press", "at": "1,2"}, '"at" applies only to move-to, not press'),
        ({"action": "move-to", "at": "1,2", "size": "3,4"}, '"size" applies only to resize-to'),
        ({"action": "resize-to", "size": "3,4", "value": "x"}, '"value" applies only'),
        ({"action": "select-text", "start": 1}, "together"),
        ({"action": "select-text", "end": 1}, "together"),
        ({"action": "select-text", "start": 0, "end": 2, "value": "0,2"}, "not both"),
        ({"action": "select-text", "start": 5, "end": 2}, "must not exceed"),
        ({"action": "select-text"}, "requires a range"),
        ({"action": "press", "start": 0, "end": 2}, "applies only to select-text"),
        ({"action": "select-text", "start": -1, "end": 2}, "between 0 and"),
    ],
)
def test_select_text_range_mistakes_are_refused_before_any_lookup(
    mcp, arguments, needle
):
    result = mcp.call_tool(
        "action", {"selector": "text_field", "app": "no-such-app", **arguments}
    )["result"]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "invalid_arguments", structured
    assert needle in structured["message"], structured["message"]


@pytest.mark.parametrize(
    "arguments, needle",
    [
        ({"op": "read", "offset": 3}, 'does not take "offset"'),
        ({"op": "range-at", "offset": 3}, 'requires "unit"'),
        ({"op": "read", "start": 3}, "together"),
        ({"op": "find"}, 'requires "find"'),
        ({"op": "lines", "limit": 5000}, "between 1 and 1000"),
    ],
)
def test_text_arguments_are_refused_before_any_lookup(mcp, arguments, needle):
    result = mcp.call_tool(
        "text", {"selector": "text_field", "app": "no-such-app", **arguments}
    )["result"]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "invalid_arguments", structured
    assert needle in structured["message"], structured["message"]


def test_cell_at_without_a_column_is_refused_before_any_lookup(mcp):
    result = mcp.call_tool(
        "table",
        {"op": "cell-at", "selector": "table", "row": 1, "app": "no-such-app"},
    )["result"]
    assert result["isError"] is True
    assert result["structuredContent"]["kind"] == "invalid_arguments"
    assert 'requires "row" and "column"' in result["structuredContent"]["message"]


RELATION_KINDS = [
    "labelled_by",
    "label_for",
    "described_by",
    "description_for",
    "details",
    "details_for",
    "controls",
    "controlled_by",
    "flows_to",
    "flows_from",
    "error_message",
    "error_for",
    "owns",
    "member_of",
    "linked",
]


def test_the_tree_tool_offers_its_detail(mcp):
    props = _tools_by_name(mcp)["tree"]["inputSchema"]["properties"]
    assert props["detail"]["items"]["enum"] == ["text", "formatting", "relations"]


def test_tree_relations_are_bounded_and_report_truncation(mcp, app_pid):
    """`detail: ["relations"]` caps each node's list per kind and says so, in
    the `relations` tool's `{count, returned, truncated, elements}` shape."""
    result = mcp.call_tool(
        "tree", {"pid": app_pid, "max_nodes": 300, "detail": ["relations"]}
    )["result"]
    assert result["isError"] is False, result["content"]
    structured = result["structuredContent"]
    limit = structured["truncated"]["relation_limit"]
    assert isinstance(limit, int) and limit > 0, structured["truncated"]
    cut = False

    def walk(node):
        nonlocal cut
        for kind, entry in node.get("relations", {}).items():
            assert set(entry) == {"count", "returned", "truncated", "elements"}, (kind, entry)
            assert entry["returned"] == len(entry["elements"]) <= limit, (kind, entry)
            assert entry["truncated"] == (entry["count"] > entry["returned"]), (kind, entry)
            cut = cut or entry["truncated"]
            for target in entry["elements"]:
                assert target["ref"], target
        for child in node.get("children", []):
            walk(child)

    walk(structured["tree"])
    assert structured["truncated"]["by_relations"] == cut, structured["truncated"]


def test_the_tree_tool_offers_a_bounded_node_cap(mcp):
    props = _tools_by_name(mcp)["tree"]["inputSchema"]["properties"]
    assert props["max_nodes"]["minimum"] == 1
    assert props["max_nodes"]["maximum"] == 2000


@pytest.mark.parametrize("max_nodes", [0, 2001, -1])
def test_a_tree_node_cap_outside_its_bounds_is_refused_before_any_lookup(
    mcp, max_nodes
):
    result = mcp.call_tool("tree", {"app": "no-such-app", "max_nodes": max_nodes})[
        "result"
    ]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "invalid_arguments", structured
    assert "between 1 and 2000" in structured["message"], structured["message"]


@pytest.mark.parametrize("detail", [["styles"], "text", [1]])
def test_a_tree_detail_mistake_is_refused_before_any_lookup(mcp, detail):
    result = mcp.call_tool("tree", {"app": "no-such-app", "detail": detail})["result"]
    assert result["isError"] is True
    assert result["structuredContent"]["kind"] == "invalid_arguments", result


def test_the_relations_tool_lists_its_kinds(mcp):
    relations = _tools_by_name(mcp)["relations"]
    props = relations["inputSchema"]["properties"]
    assert props["kinds"]["items"]["enum"] == RELATION_KINDS
    # `selector` and `ref` are alternatives; nothing else is required.
    assert not relations["inputSchema"].get("required")
    assert {"selector", "ref", "kinds", "limit"} <= props.keys()
    assert "empty list" in relations["description"]


@pytest.mark.parametrize(
    "kinds, needle",
    [
        (["labeled_by"], "unknown relation kind"),
        ("labelled_by", "array of strings"),
    ],
)
def test_relation_kind_mistakes_are_refused_before_any_lookup(mcp, kinds, needle):
    result = mcp.call_tool(
        "relations", {"selector": "text_field", "app": "no-such-app", "kinds": kinds}
    )["result"]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "invalid_arguments", structured
    assert needle in structured["message"], structured["message"]


def test_an_empty_relation_kind_list_means_every_kind(mcp):
    """`kinds: []` reads every reported kind, as core's `relations(&[])` and
    both bindings do; it is not an argument mistake. With no such app the
    call fails on the lookup instead, which is the proof it got past parsing."""
    relations = _tools_by_name(mcp)["relations"]
    kinds_doc = relations["inputSchema"]["properties"]["kinds"]["description"]
    assert "pass an empty list" in kinds_doc
    result = mcp.call_tool(
        "relations", {"selector": "text_field", "app": "no-such-app", "kinds": []}
    )["result"]
    assert result["isError"] is True
    assert result["structuredContent"]["kind"] != "invalid_arguments", result


# ── Shell surfaces ───────────────────────────────────────────────────────────

# The Rust side derives its advertised list from `ShellSurfaceKind::ALL`, so
# this set is the assertion against it, not a copy of it: adding a core variant
# fails `test_the_element_tools_offer_the_shell_argument_with_its_kinds` until
# someone confirms the new kind belongs on the wire.
SHELL_KINDS = {
    "menu_bar",
    "status_items",
    "taskbar",
    "panel",
    "dock",
    "desktop",
    "flyout",
    "unknown",
}


# What the desktop this suite runs on must vend, per platform. The point is
# that an empty listing fails here rather than passing as a quietly narrower
# run: every shell assertion below used to sit behind a guard an empty listing
# satisfied, so `list_shell_surfaces` returning `[]` on all three platforms
# would have kept the whole file green (issue #383).
#
# * Windows — explorer.exe owns a `Shell_TrayWnd` taskbar in every interactive
#   session, the same session property the UIA tests already rely on.
# * macOS — the Dock and Finder always own windows in a live session; the AX
#   backend says as much itself, treating an empty CGWindowList as a failed
#   call rather than an empty desktop. Which *kinds* get listed depends on
#   what is frontmost, so only presence is asserted here; the menu bar itself
#   is pinned in xa11y/tests/integ/shell.rs.
# * Linux — the app suites run on a bare Xvfb display, where nothing vends a
#   `window-type:dock` frame. The Rust integ suite launches one
#   (test-apps/panel/panel.py) and asserts strictly there instead.
REQUIRED_SHELL_KINDS = {"taskbar"} if sys.platform == "win32" else set()
SHELL_UI_EXPECTED = sys.platform in ("darwin", "win32")

# A kind this platform's backend cannot classify at all: macOS never produces
# a taskbar, and neither Windows nor Linux produces a menu bar. The miss-path
# tests target it so the surface they ask for is absent by construction rather
# than absent because nothing was listed.
IMPOSSIBLE_SHELL_KIND = "taskbar" if sys.platform == "darwin" else "menu_bar"


def _assert_shell_ui_is_listed(surfaces: list[dict]) -> None:
    """Fail if the desktop owns shell UI the listing didn't report."""
    kinds = sorted(s["kind"] for s in surfaces)
    if SHELL_UI_EXPECTED:
        assert surfaces, (
            f"{sys.platform} owns shell UI, so an empty listing means the "
            "platform classifier matched nothing"
        )
    for kind in sorted(REQUIRED_SHELL_KINDS):
        assert kind in kinds, f"expected a {kind} surface; listed: {kinds}"


def _surfaces(mcp) -> list[dict]:
    """The `shell` listing, as rows of {kind, name, pid}."""
    result = mcp.call_tool("shell")["result"]
    assert result["isError"] is False, result["content"]
    structured = result["structuredContent"]
    assert structured["count"] == len(structured["surfaces"])
    return structured["surfaces"]


def test_the_shell_listing_reports_the_surfaces_this_desktop_owns(mcp):
    """The claim the tool exists for, and the one an empty listing would hide.

    See `REQUIRED_SHELL_KINDS` for what each platform owes and why.
    """
    _assert_shell_ui_is_listed(_surfaces(mcp))


def test_shell_lists_surfaces_the_other_tools_can_target(mcp):
    """Every row must be usable as a `shell` argument without translation.

    No assertion on *which* surfaces exist here: that is the runner's desktop,
    not a property of the tool. That the desktop's own shell UI is among them
    is the test above.
    """
    for surface in _surfaces(mcp):
        assert surface["kind"] in SHELL_KINDS, surface
        assert surface["name"], "a surface a caller has to recognise needs a name"
        assert surface["pid"] is None or surface["pid"] > 0, surface


def test_the_shell_tool_states_what_enumeration_does_and_does_not_do(mcp):
    """The mutation model is the part an agent cannot infer by calling it.

    Hidden tray icons do not exist until the caller presses the chevron, so
    the description says so rather than leaving it to be discovered.
    """
    tools = {t["name"]: t for t in mcp.request(1, "tools/list")["result"]["tools"]}
    description = tools["shell"]["description"]
    assert "listing is live" in description
    assert "only while it is open" in description, "a flyout is not permanent"
    assert "never opens or presses anything" in description
    assert "Show Hidden Icons" in description, "spell the overflow workflow out"


def test_the_element_tools_offer_the_shell_argument_with_its_kinds(mcp):
    tools = {t["name"]: t for t in mcp.request(1, "tools/list")["result"]["tools"]}
    for name in ("tree", "find", "action"):
        shell = tools[name]["inputSchema"]["properties"]["shell"]
        assert set(shell["enum"]) == SHELL_KINDS, name
        assert "Mutually exclusive with `app`" in shell["description"], name


def test_app_and_shell_together_are_refused(mcp):
    """Two different things to search: picking one silently acts on the wrong one."""
    result = mcp.call_tool("find", {"selector": "button", "app": "X", "shell": "taskbar"})[
        "result"
    ]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "invalid_arguments"
    assert '"app"' in structured["message"] and '"shell"' in structured["message"]
    assert "--" not in structured["message"], "no flags exist on this surface"


def test_find_refuses_a_ref_beside_a_target(mcp):
    """Both say where to search, so neither can be dropped silently (#804)."""
    result = mcp.call_tool("find", {"selector": "button", "ref": "c1:0", "app": "X"})[
        "result"
    ]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "invalid_arguments"
    assert '"app"' in structured["message"] and '"ref"' in structured["message"]


def test_find_with_a_ref_searches_inside_that_element(mcp, app_pid):
    """`find` with a `ref` is the MCP form of `Element.locator` (#804)."""
    # Deeper than the default: Electron on macOS nests its first button below it.
    tree = mcp.call_tool("tree", {"pid": app_pid, "max_depth": 40, "max_nodes": 300})[
        "result"
    ]
    assert not tree["isError"], tree

    def count(node, role):
        return sum(
            (child["role"] == role) + count(child, role)
            for child in node.get("children", [])
        )

    def scopes(node):
        if "subtree_truncated" not in json.dumps(node) and count(node, "button"):
            yield node
        for child in node.get("children", []):
            yield from scopes(child)

    scope = min(
        scopes(tree["structuredContent"]["tree"]),
        key=lambda n: count(n, "button"),
        default=None,
    )
    assert scope is not None, "the test app has buttons"
    found = mcp.call_tool("find", {"selector": "button", "ref": scope["ref"]})["result"]
    assert not found["isError"], found
    structured = found["structuredContent"]
    assert structured["match_count"] == count(scope, "button")
    assert structured["ref"] == scope["ref"]


def test_an_unknown_shell_kind_names_the_kinds_that_exist(mcp):
    """A typo is fixable, so it comes back as arguments to fix, not a failure."""
    result = mcp.call_tool("find", {"selector": "button", "shell": "task_bar"})["result"]
    assert result["isError"] is True
    message = result["structuredContent"]["message"]
    assert result["structuredContent"]["kind"] == "invalid_arguments"
    assert "task_bar" in message, message
    for kind in SHELL_KINDS:
        assert kind in message, f"{kind} must be offered: {message}"


def test_targeting_a_surface_that_is_not_there_reports_what_is(mcp):
    """Tenet 6 on the shell: the candidate list is the way out of the miss.

    The target is a kind this backend cannot classify at all, so the miss is
    the same one on every runner — and on a desktop that owns shell UI the
    candidate list has to name it, which is what an empty listing used to make
    vacuously true.
    """
    surfaces = _surfaces(mcp)
    _assert_shell_ui_is_listed(surfaces)
    present = {s["kind"] for s in surfaces}
    assert IMPOSSIBLE_SHELL_KIND not in present, (
        f"{sys.platform} listed a {IMPOSSIBLE_SHELL_KIND} surface, which its "
        f"backend has no branch for: {sorted(present)}"
    )

    result = mcp.call_tool("find", {"selector": "*", "shell": IMPOSSIBLE_SHELL_KIND})[
        "result"
    ]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "no_match"
    assert IMPOSSIBLE_SHELL_KIND in structured["message"], structured["message"]
    if present:
        candidates = " ".join(structured["diagnosis"]["candidates"])
        assert any(kind in candidates for kind in present), candidates


def test_find_can_search_a_listed_shell_surface(mcp):
    """The claim the feature exists for: a surface is an ordinary search root.

    The target is a kind this platform must vend where there is one, so the
    search runs against real shell UI rather than against whatever happened to
    be listed. Only a desktop that owes no surface at all (Linux here) can
    reach the skip.
    """
    surfaces = _surfaces(mcp)
    _assert_shell_ui_is_listed(surfaces)
    if not surfaces:
        pytest.skip("this desktop vends no shell surfaces")
    kinds = [s["kind"] for s in surfaces]
    unique = next((k for k in kinds if kinds.count(k) == 1), None)
    required = next((k for k in sorted(REQUIRED_SHELL_KINDS) if kinds.count(k) == 1), None)
    target = required or unique
    if target is None:
        pytest.skip("every listed surface shares its kind with another")

    result = mcp.call_tool("find", {"selector": "*", "limit": 1, "shell": target})["result"]
    if result["isError"]:
        # An empty surface is a legitimate answer for whatever this desktop
        # happens to run; it is not one for the shell UI the platform owes,
        # which always has a tree under it.
        assert target != required, (
            f"the {target} surface matched nothing: {result['structuredContent']}"
        )
        assert result["structuredContent"]["kind"] == "no_match", result["structuredContent"]
        return
    structured = result["structuredContent"]
    assert structured["shell"]["kind"] == target
    assert "application" not in structured, "a taskbar is not an application"


def test_a_second_surface_of_one_kind_is_refused_with_its_pids(mcp):
    """Ambiguity is refused rather than first-matched, as `action` already does."""
    surfaces = _surfaces(mcp)
    kinds = [s["kind"] for s in surfaces]
    duplicated = next((k for k in kinds if kinds.count(k) > 1), None)
    if duplicated is None:
        pytest.skip("no two surfaces on this desktop share a kind")

    result = mcp.call_tool("find", {"selector": "*", "shell": duplicated})["result"]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "ambiguous_shell_surface"
    assert structured["shell_kind"] == duplicated
    assert structured["match_count"] == kinds.count(duplicated)
    assert structured["diagnosis"]["candidates"], "without the pids there is no way out"
    assert "pid" in structured["message"]

    # And the pid the candidate list points at is one the tool accepts.
    pid = next(s["pid"] for s in surfaces if s["kind"] == duplicated)
    if pid is None:
        return
    # `pid` is the only disambiguator there is, so it cannot separate several
    # surfaces owned by ONE process — the real case being two panel frames from
    # a single xfce4-panel. Narrowing by pid then still comes back ambiguous,
    # which is the honest answer the `--shell` help and the MCP `pid`
    # description both state; asserting it succeeds would assert a lever that
    # does not exist. An index/stable-id disambiguator is the follow-up.
    same_kind_pids = [s["pid"] for s in surfaces if s["kind"] == duplicated]
    if len(set(same_kind_pids)) < len(same_kind_pids):
        pytest.skip(
            f"the {duplicated} surfaces on this desktop share a pid "
            f"({same_kind_pids}); pid cannot narrow same-process surfaces"
        )
    narrowed = mcp.call_tool(
        "find", {"selector": "*", "limit": 1, "shell": duplicated, "pid": pid}
    )["result"]
    if narrowed["isError"]:
        assert narrowed["structuredContent"]["kind"] != "ambiguous_shell_surface"


def test_apps_lists_the_running_test_app(mcp, app_pid):
    """By pid, which is the only identifier the fixture actually knows.

    The matrix key (`qt`, `gtk`) is a launcher recipe name, not an
    accessibility name: the Qt app reports itself as `Python` on macOS,
    because that is the process the interpreter runs as.
    """
    result = mcp.call_tool("apps")["result"]
    assert result["isError"] is False
    structured = result["structuredContent"]
    assert structured["count"] == len(structured["applications"])
    listed = {a["pid"]: a for a in structured["applications"]}
    assert app_pid in listed, f"pid {app_pid} not among {sorted(listed)}"
    assert listed[app_pid]["name"], "a listed application must carry a name"


def test_windows_lists_the_test_apps_windows(mcp, app_pid, app_name):
    """The `windows` tool must enumerate the test app's top-level windows.

    The filtered (by pid) and unfiltered paths must both be exercised: the
    dedup-by-pid logic that keeps a window/dialog pair from listing the same
    process twice only runs on the unfiltered path, and only the filtered path
    pins the listing to one app for the assertions below.

    Not every app exposes a window-like element, so a count of zero is the
    provider answering honestly — skip, since the per-app matrix is the Rust integ suite's
    ground truth and this file's point is the wire shape.
    """
    by_pid = mcp.call_tool("windows", {"pid": app_pid})["result"]
    assert by_pid["isError"] is False, by_pid["content"]
    structured = by_pid["structuredContent"]
    assert structured["count"] == len(structured["windows"])
    assert structured["returned"] == structured["count"], structured
    assert structured["truncated"] is False, structured
    assert structured["errors"] == [], structured
    windows = structured["windows"]
    if not windows:
        pytest.skip(f"{app_name!r} exposes no window-like element")
    # A window carries its role; `name` may legitimately be absent (an
    # unnamed egui window), so it must not be required.
    for w in windows:
        assert w["role"], "a listed window always carries a role"
        assert w["ref"], "a listed window carries a ref, as `find` matches do"

    # The ref names that window: `relations` resolves it without a selector.
    # Whether the platform can then answer for a window is a separate question
    # (Electron on macOS answers AXTitleUIElement with kAXErrorFailure, which
    # is reported as a platform error rather than as no relations), so only a
    # failure of the ref itself fails this test.
    by_ref = mcp.call_tool("relations", {"ref": windows[0]["ref"]})["result"]
    if by_ref["isError"]:
        assert by_ref["structuredContent"]["kind"] == "platform", by_ref["content"]
    else:
        # The subject comes back with the ref it was asked by, as every
        # element a result returns carries one.
        element = by_ref["structuredContent"]["element"]
        assert element["ref"] == windows[0]["ref"], element
    # An empty `kinds` is every kind, the same answer as omitting it.
    by_ref_empty = mcp.call_tool(
        "relations", {"ref": windows[0]["ref"], "kinds": []}
    )["result"]
    assert by_ref_empty["isError"] == by_ref["isError"], by_ref_empty["content"]
    if not by_ref["isError"]:
        empty_kinds = [r["kind"] for r in by_ref_empty["structuredContent"]["relations"]]
        assert empty_kinds == [r["kind"] for r in by_ref["structuredContent"]["relations"]]

    # The unfiltered listing must contain the same window set; names are
    # matched when present, since the pid filter is not carried in the
    # window payloads.
    unfiltered = mcp.call_tool("windows")["result"]
    assert unfiltered["isError"] is False, unfiltered["content"]
    all_names = {
        w["name"] for w in unfiltered["structuredContent"]["windows"] if w.get("name")
    }
    named = [w["name"] for w in windows if w.get("name")]
    missing = [n for n in named if n not in all_names]
    assert not missing, f"unfiltered listing lost the test app windows: {missing}"


def test_windows_tool_reports_limit_truncation_honestly(mcp, app_pid):
    """A `limit` below the count must say it truncated, never silently shorten.

    The test app usually has a single window, in which case a limit of 1
    returns everything and the truncated flag is simply false — the contract
    fields must be present either way, so a model cannot mistake an absent
    field for a complete result.
    """
    structured = mcp.call_tool("windows", {"pid": app_pid, "limit": 1})["result"]
    assert structured["isError"] is False, structured["content"]
    payload = structured["structuredContent"]
    assert "truncated" in payload, "truncation status must be explicit"
    assert "errors" in payload, "partial failures must be reported, not hidden"
    assert payload["returned"] == len(payload["windows"])
    if payload["count"] > 1:
        assert payload["truncated"] is True, payload
        assert payload["returned"] == 1, payload
        assert any(
            c["text"] for c in structured["content"]
        ), "the serialized result must reach the text channel"
    else:
        assert payload["truncated"] is False, payload


def test_enable_web_accessibility_reaches_the_platform(mcp, app_pid, app_name):
    """macOS takes the request; Linux and Windows refuse it with guidance.

    The suite's Electron starts with its web tree already on, so on macOS the
    content is there and the call succeeds. The refusal elsewhere is a tool
    error, since a model can act on it (relaunch the app with the flag).
    """
    if app_name != "electron":
        pytest.skip("enable_web_accessibility is exercised against the Electron app")
    response = mcp.call_tool("enable_web_accessibility", {"pid": app_pid})
    assert "error" not in response, response
    result = response["result"]
    structured = result["structuredContent"]
    if sys.platform == "darwin":
        assert result["isError"] is False, result["content"]
        assert structured["ok"] is True, structured
        assert structured["pid"] == app_pid, structured
        return
    assert result["isError"] is True, structured
    assert structured["tool"] == "enable_web_accessibility", structured
    assert structured["kind"] == "unsupported", structured
    if sys.platform.startswith("linux"):
        assert "--force-renderer-accessibility" in structured["message"], structured
    else:
        assert "UI Automation" in structured["message"], structured


def _find_mcp_window_target(
    mcp, app_pid: int, *required_actions: str
) -> tuple[tuple[dict, str] | None, list[tuple[str, str, list[dict]]]]:
    """Pick a top-level window whose `role[name=...]` selector matches it alone.

    A name unique among the `windows` tool's top-level windows is not enough:
    `action` resolves the selector against the whole tree, so a descendant
    with the same role and name makes it ambiguous. Each candidate selector
    is therefore resolved with `find` before it is used.

    Returns the target, or None plus every ambiguous candidate as
    (selector, name, matches) for `_no_mcp_window_target` to judge.
    """
    result = mcp.call_tool("windows", {"pid": app_pid})["result"]
    assert result["isError"] is False, result["content"]
    windows = result["structuredContent"]["windows"]
    names = [w.get("name") for w in windows]
    ambiguous = []
    for window in windows:
        name = window.get("name")
        actions = window.get("actions", [])
        if (
            not name
            or '"' in name
            or names.count(name) != 1
            or not all(action in actions for action in required_actions)
        ):
            continue
        selector = f'{window["role"]}[name="{name}"]'
        found = mcp.call_tool(
            "find", {"pid": app_pid, "selector": selector, "limit": 10}
        )["result"]
        assert found["isError"] is False, found["content"]
        structured = found["structuredContent"]
        assert structured["match_count"] >= 1, (
            f"{selector} came from `windows` but `find` matches nothing"
        )
        if structured["match_count"] == 1:
            return (window, selector), ambiguous
        ambiguous.append((selector, name, structured["matches"]))
    return None, ambiguous


def _is_uwp_frame_shape(name: str, matches: list[dict]) -> bool:
    """The three same-named windows a UWP frame exposes, and nothing else.

    ApplicationFrameWindow, its title-bar window (the only one that reports
    the title as its value), and the hosted CoreWindow.
    """
    return len(matches) == 3 and [m.get("value") for m in matches].count(name) == 1


def _no_mcp_window_target(
    app_name: str, ambiguous: list[tuple[str, str, list[dict]]], what: str
):
    """Skip or fail when no window could be targeted by name.

    Only the uwp cell may skip for ambiguity, and only for the exact UWP
    frame shape (`_is_uwp_frame_shape`), which is matrix gap
    `uwp_frame_window_name_shared`. Any other ambiguity, on any cell, is a
    regression and fails. With no candidate at all the test skips, as it
    always has.
    """
    for selector, name, matches in ambiguous:
        if app_name == "uwp" and _is_uwp_frame_shape(name, matches):
            pytest.skip(
                "uwp_frame_window_name_shared: the UWP frame window, its title "
                f"bar and its CoreWindow all match {selector}"
            )
        pytest.fail(f"{selector} is ambiguous on {app_name}: {matches}")
    pytest.skip(f"no uniquely named window advertises {what}")


def _mcp_window_target(
    mcp, app_pid: int, app_name: str, *required_actions: str
) -> tuple[dict, str]:
    """Return a uniquely addressable window advertising every requested action."""
    target, ambiguous = _find_mcp_window_target(mcp, app_pid, *required_actions)
    if target is not None:
        return target
    _no_mcp_window_target(app_name, ambiguous, ", ".join(required_actions))


def _mcp_window_by_selector(mcp, app_pid: int, selector: str) -> dict | None:
    result = mcp.call_tool(
        "find", {"pid": app_pid, "selector": selector, "limit": 2}
    )["result"]
    if result["isError"]:
        return None
    matches = result["structuredContent"]["matches"]
    assert len(matches) <= 1, f"the mutation target stopped being unique: {matches}"
    return matches[0] if matches else None


def _wait_for_mcp_window(mcp, app_pid: int, selector: str, predicate, what: str) -> dict:
    deadline = time.monotonic() + 5.0
    last = None
    while time.monotonic() < deadline:
        last = _mcp_window_by_selector(mcp, app_pid, selector)
        if last is not None and predicate(last):
            return last
        time.sleep(0.1)
    pytest.fail(f"timed out waiting for {what}; last window payload: {last}")


def _best_effort_mcp_action(mcp, payload: dict) -> None:
    """Run cleanup without replacing the assertion or transport error."""
    try:
        mcp.call_tool("action", payload)
    except BaseException:  # noqa: BLE001, S110 - cleanup must never win
        pass


def test_mcp_minimize_restore_mutates_and_reports_window_state(
    mcp, app_pid, app_name
):
    """MCP window actions must change observable state, not merely return ok."""
    if sys.platform == "darwin":
        pytest.skip(
            "macOS removes minimized windows from app enumeration, so a fresh "
            "MCP request cannot target one to observe or restore it; the retained "
            f"Element path covers the {app_name} mutation"
        )
    window, selector = _mcp_window_target(mcp, app_pid, app_name, "minimize", "restore")
    assert "minimize" in window["actions"] and "restore" in window["actions"]
    needs_restore = False
    try:
        minimized = mcp.call_tool(
            "action",
            {"pid": app_pid, "action": "minimize", "selector": selector},
        )["result"]
        assert minimized["isError"] is False, minimized["content"]
        assert minimized["structuredContent"]["ok"] is True
        needs_restore = True
        _wait_for_mcp_window(
            mcp,
            app_pid,
            selector,
            lambda w: w["states"].get("minimized") is True,
            "MCP minimize to report minimized=true",
        )

        restored = mcp.call_tool(
            "action",
            {"pid": app_pid, "action": "restore", "selector": selector},
        )["result"]
        assert restored["isError"] is False, restored["content"]
        _wait_for_mcp_window(
            mcp,
            app_pid,
            selector,
            lambda w: w["states"].get("minimized") is False,
            "MCP restore to report minimized=false",
        )
        needs_restore = False
    finally:
        # A failed assertion must not leave the shared fixture minimized.
        if needs_restore:
            _best_effort_mcp_action(
                mcp,
                {"pid": app_pid, "action": "restore", "selector": selector},
            )


def test_mcp_screen_fill_restore_mutates_and_reports_window_state(
    mcp, app_pid, app_name
):
    """MCP screen-fill actions must change observable state, not merely return ok.

    macOS exposes ``enter-fullscreen`` (``AXFullScreen``); Windows exposes
    ``maximize`` (UIA ``WindowVisualState``). Each is asserted against its own
    state, and the other state must not become true — the two operations are
    deliberately not the same bit.
    """
    candidate = None
    ambiguous = []
    # The `action` tool takes the CLI's hyphenated verb; the `windows` tool
    # lists the element's actions, which are snake_case.
    for action, listed, state, other in (
        ("enter-fullscreen", "enter_fullscreen", "fullscreen", "maximized"),
        ("maximize", "maximize", "maximized", "fullscreen"),
    ):
        target, why = _find_mcp_window_target(mcp, app_pid, listed, "restore")
        ambiguous.extend(why)
        if target is not None:
            candidate = (action, listed, state, other, target)
            break
    if candidate is None:
        _no_mcp_window_target(
            app_name, ambiguous, "a screen-filling verb with restore"
        )
    action, listed, state, other, (window, selector) = candidate
    assert listed in window["actions"] and "restore" in window["actions"]
    needs_restore = False
    try:
        filled = mcp.call_tool(
            "action",
            {"pid": app_pid, "action": action, "selector": selector},
        )["result"]
        assert filled["isError"] is False, filled["content"]
        assert filled["structuredContent"]["ok"] is True
        needs_restore = True
        observed = _wait_for_mcp_window(
            mcp,
            app_pid,
            selector,
            lambda w: w["states"].get(state) is True,
            f"MCP {action} to report {state}=true",
        )
        # X11 EWMH observes both states, so the other one reads False there;
        # macOS and Windows leave it unknown (None). Either way it is not True.
        assert observed["states"].get(other) is not True, (
            f"{other} must not become true after {action}"
        )

        restored = mcp.call_tool(
            "action",
            {"pid": app_pid, "action": "restore", "selector": selector},
        )["result"]
        assert restored["isError"] is False, restored["content"]
        needs_restore = False
        _wait_for_mcp_window(
            mcp,
            app_pid,
            selector,
            lambda w: w["states"].get(state) is False,
            f"MCP restore to report {state}=false",
        )
    finally:
        # A failed assertion must not leave the shared fixture fullscreen.
        if needs_restore:
            _best_effort_mcp_action(
                mcp,
                {"pid": app_pid, "action": "restore", "selector": selector},
            )


def test_mcp_move_to_mutates_and_restores_window_bounds(mcp, app_pid, app_name):
    """The MCP geometry payload must reach the platform and move the window."""
    window, selector = _mcp_window_target(mcp, app_pid, app_name, "move_to")
    bounds = window.get("bounds")
    if not bounds:
        pytest.skip("the move_to window reports no restorable bounds")
    original = (bounds["x"], bounds["y"])
    moved_to = (original[0] + 10, original[1] + 10)
    try:
        moved = mcp.call_tool(
            "action",
            {
                "pid": app_pid,
                "action": "move-to",
                "selector": selector,
                "at": f"{moved_to[0]},{moved_to[1]}",
            },
        )["result"]
        assert moved["isError"] is False, moved["content"]
        if app_name == "qt" and sys.platform == "win32":
            _wait_for_mcp_window(
                mcp,
                app_pid,
                selector,
                lambda w: abs(w["bounds"]["x"] - original[0]) > 2
                or abs(w["bounds"]["y"] - original[1]) > 2,
                "Qt/UIA move-to to produce an observable bounds change",
            )
            pytest.skip(
                "Qt/UIA interprets requested client coordinates as decorated "
                "outer coordinates; tracked as qt_windows_geometry_offsets"
            )
        _wait_for_mcp_window(
            mcp,
            app_pid,
            selector,
            lambda w: abs(w["bounds"]["x"] - moved_to[0]) <= 2
            and abs(w["bounds"]["y"] - moved_to[1]) <= 2,
            "MCP move-to to change the reported bounds",
        )
        restored = mcp.call_tool(
            "action",
            {
                "pid": app_pid,
                "action": "move-to",
                "selector": selector,
                "at": f"{original[0]},{original[1]}",
            },
        )["result"]
        assert restored["isError"] is False, restored["content"]
        _wait_for_mcp_window(
            mcp,
            app_pid,
            selector,
            lambda w: abs(w["bounds"]["x"] - original[0]) <= 2
            and abs(w["bounds"]["y"] - original[1]) <= 2,
            "MCP move-to to restore the original bounds",
        )
    except BaseException:
        # Best-effort cleanup; the original assertion/error wins.
        _best_effort_mcp_action(
            mcp,
            {
                "pid": app_pid,
                "action": "move-to",
                "selector": selector,
                "at": f"{original[0]},{original[1]}",
            },
        )
        raise


def test_mcp_resize_to_mutates_and_restores_window_bounds(mcp, app_pid, app_name):
    """MCP's size payload must reach the provider and change reported bounds."""
    window, selector = _mcp_window_target(mcp, app_pid, app_name, "resize_to")
    bounds = window.get("bounds")
    if not bounds:
        pytest.skip("the resize_to window reports no restorable bounds")
    original = (bounds["width"], bounds["height"])
    # Shrink, never grow: the window server keeps a window inside the screen's
    # visible frame, and on a small runner display the test app opens already
    # filling the visible height, so a grown target is refused (the Qt/macOS
    # cell failed exactly that way). A smaller rect always fits, as long as it
    # stays above the fixture's minimum size: the Qt fixture's minimum is set
    # well below its 800x600 initial size for this reason.
    resized_to = (original[0] - 50, original[1] - 50)
    needs_restore = False
    try:
        resized = mcp.call_tool(
            "action",
            {
                "pid": app_pid,
                "action": "resize-to",
                "selector": selector,
                "size": f"{resized_to[0]},{resized_to[1]}",
            },
        )["result"]
        assert resized["isError"] is False, resized["content"]
        assert resized["structuredContent"]["ok"] is True
        needs_restore = True
        if app_name == "qt" and sys.platform == "win32":
            _wait_for_mcp_window(
                mcp,
                app_pid,
                selector,
                lambda w: abs(w["bounds"]["width"] - original[0]) > 2
                or abs(w["bounds"]["height"] - original[1]) > 2,
                "Qt/UIA resize-to to produce an observable bounds change",
            )
            pytest.skip(
                "Qt/UIA interprets requested client size as decorated outer "
                "bounds; tracked as qt_windows_geometry_offsets"
            )
        # Windows-only: UIA TransformPattern.Resize answers success without
        # moving these frameworks' bounds. On macOS resize_to verifies its own
        # write and would have raised above instead of returning ok.
        if sys.platform == "win32" and app_name in {"egui", "tauri", "winforms", "wpf"}:
            gap = (
                "tauri_desktop_resize_noop"
                if app_name == "tauri"
                else f"{app_name}_transform_resize_noop"
            )
            pytest.skip(
                f"{app_name} accepts Resize without changing bounds ({gap})"
            )
        _wait_for_mcp_window(
            mcp,
            app_pid,
            selector,
            lambda w: abs(w["bounds"]["width"] - resized_to[0]) <= 2
            and abs(w["bounds"]["height"] - resized_to[1]) <= 2,
            "MCP resize-to to change the reported bounds",
        )
        restored = mcp.call_tool(
            "action",
            {
                "pid": app_pid,
                "action": "resize-to",
                "selector": selector,
                "size": f"{original[0]},{original[1]}",
            },
        )["result"]
        assert restored["isError"] is False, restored["content"]
        _wait_for_mcp_window(
            mcp,
            app_pid,
            selector,
            lambda w: abs(w["bounds"]["width"] - original[0]) <= 2
            and abs(w["bounds"]["height"] - original[1]) <= 2,
            "MCP resize-to to restore the original bounds",
        )
        needs_restore = False
    finally:
        if needs_restore:
            _best_effort_mcp_action(
                mcp,
                {
                    "pid": app_pid,
                    "action": "resize-to",
                    "selector": selector,
                    "size": f"{original[0]},{original[1]}",
                },
            )


def test_the_app_argument_resolves_the_same_application_as_pid(mcp, app_pid):
    """Both targeting arguments must reach the same application.

    `app` matches the name exactly (`App::by_name`), so the name has to come
    from the `apps` listing rather than from the matrix key — which is the
    same thing a model has to do, and the reason `apps` exists.
    """
    listing = mcp.call_tool("apps")["result"]["structuredContent"]["applications"]
    reported = next(a["name"] for a in listing if a["pid"] == app_pid)
    if sum(1 for a in listing if a["name"] == reported) > 1:
        pytest.skip(f"more than one running application is named {reported!r}")

    by_name = mcp.call_tool("tree", {"app": reported, "max_depth": 0})["result"]
    assert by_name["isError"] is False, by_name["content"]
    assert by_name["structuredContent"]["pid"] == app_pid


def test_the_app_argument_does_not_match_a_substring(mcp, app_pid):
    """The schema says exact, so a prefix of a real name must not resolve.

    The suite itself made this mistake: it passed the matrix key (`winforms`)
    where the application answers to `xa11y-winforms-test-app`.
    """
    listing = mcp.call_tool("apps")["result"]["structuredContent"]["applications"]
    reported = next(a["name"] for a in listing if a["pid"] == app_pid)
    if len(reported) < 2:
        pytest.skip(f"{reported!r} is too short to take a proper prefix of")
    prefix = reported[:-1]
    if any(a["name"] == prefix for a in listing):
        pytest.skip(f"{prefix!r} is itself a running application")

    result = mcp.call_tool("tree", {"app": prefix})["result"]
    assert result["isError"] is True, f"{prefix!r} must not resolve {reported!r}"
    assert result["structuredContent"]["kind"] in {"no_match", "timeout"}


def test_tree_is_depth_limited_and_reports_truncation(mcp, app_pid):
    result = mcp.call_tool("tree", {"pid": app_pid, "max_depth": 1})["result"]
    assert result["isError"] is False
    structured = result["structuredContent"]
    assert structured["max_depth"] == 1
    assert "truncated" in structured, "a shortened tree must say so"
    root = structured["tree"]
    assert root["role"], "every node carries a role"
    for child in root.get("children", []):
        assert "children" not in child, "max_depth=1 stops after direct children"


def test_tree_max_nodes_cuts_the_tree_and_reports_its_own_limit(mcp, app_pid):
    result = mcp.call_tool("tree", {"pid": app_pid, "max_nodes": 3})["result"]
    assert result["isError"] is False, result["content"]
    structured = result["structuredContent"]
    assert structured["truncated"]["node_limit"] == 3, structured["truncated"]

    def count(node):
        return 1 + sum(count(c) for c in node.get("children", []))

    assert count(structured["tree"]) <= 3
    if structured["truncated"]["by_node_limit"]:
        assert '"subtree_truncated": true' in json.dumps(structured["tree"])


def test_tree_defaults_to_a_bounded_depth(mcp, app_pid):
    structured = mcp.call_tool("tree", {"pid": app_pid})["result"]["structuredContent"]
    assert structured["max_depth"] == 12, "the default must be bounded, not unlimited"


def _walk(node):
    yield node
    for child in node.get("children", []):
        yield from _walk(child)


def test_a_depth_cut_is_marked_on_the_node_that_lost_its_children(mcp, app_pid):
    """A pruned node read as a leaf is the silent shortening the bound forbids.

    At `max_depth: 1` the application's top-level children are the frontier.
    Their roles vary by toolkit (GTK's top level is not always `window`), so
    the test goes by position. The depth limit reads no children below it,
    not even to count them, so every frontier node is marked and none claims
    a count.
    """
    structured = mcp.call_tool("tree", {"pid": app_pid, "max_depth": 1})["result"][
        "structuredContent"
    ]
    assert structured["truncated"]["by_depth"] is True, structured["truncated"]
    root = structured["tree"]
    frontier = root.get("children", [])
    assert frontier, root
    for child in frontier:
        assert "children" not in child, child
        assert child.get("subtree_truncated") is True, child
        assert "children_count" not in child, child


def test_an_uncut_tree_marks_no_node(mcp, app_pid):
    """When neither limit bit, no node may claim it lost children."""
    structured = mcp.call_tool("tree", {"pid": app_pid, "max_depth": 64})["result"][
        "structuredContent"
    ]
    cut = structured["truncated"]
    marked = [n for n in _walk(structured["tree"]) if n.get("subtree_truncated")]
    if not cut["by_depth"] and not cut["by_node_limit"]:
        assert not marked, marked[:3]
    else:
        assert marked, "a reported cut must be locatable on some node"
    for node in marked:
        assert node["children_count"] > len(node.get("children", [])), node


def _element_bounds_are_pointer_targets() -> bool:
    """Whether this session's input backend takes element bounds as screen points.

    Mirrors the input-simulation branch of `select_backend_from` in
    `xa11y-linux/src/session.rs`: Linux uses uinput, whose element bounds are
    not screen coordinates, on a Wayland session or with no X display at all
    (#573). Every other platform shares one coordinate space between bounds
    and pointer.
    """
    if not sys.platform.startswith("linux"):
        return True
    forced = os.environ.get("XA11Y_LINUX_INPUT_BACKEND", "").strip().lower()
    if forced not in ("", "auto"):
        return forced == "x11"
    session = os.environ.get("XDG_SESSION_TYPE", "").strip().lower()
    wayland = bool(os.environ.get("WAYLAND_DISPLAY"))
    x11 = bool(os.environ.get("DISPLAY"))
    if session == "wayland" and wayland:
        return False
    if session == "x11" and x11:
        return True
    return x11 and not wayland


def test_find_reports_bounds_and_a_precomputed_center(mcp, app_pid):
    """Named, because `button` alone leads with window chrome on Windows.

    Title-bar buttons report no bounds at all, so indexing `matches[0]` was a
    `KeyError` there rather than the assertion this test means to make.

    Where element bounds are not screen coordinates (Wayland, #573) the
    center is withheld and the result says why instead. The integ cells this
    suite runs in are X11, macOS and Windows, so that branch is asserted by
    `xa11y/tests/integ/mcp.rs` in the native Wayland job.
    """
    result = mcp.call_tool("find", {"pid": app_pid, "selector": 'button[name="OK"]'})[
        "result"
    ]
    assert result["isError"] is False, result["content"]
    structured = result["structuredContent"]
    assert structured["match_count"] >= 1
    first = structured["matches"][0]
    assert first["role"] == "button"
    bounds = first["bounds"]
    if not _element_bounds_are_pointer_targets():
        assert "center" not in first, first
        assert "not screen coordinates" in structured["center_unavailable"], structured
        return
    assert "center_unavailable" not in structured, structured
    center = first["center"]
    assert center["x"] == bounds["x"] + bounds["width"] // 2
    assert center["y"] == bounds["y"] + bounds["height"] // 2


# Apps whose test page shows a password entry named "Password" (#522).
PASSWORD_APPS = {"cocoa", "tauri", "electron", "winforms", "wpf"}


def test_find_flags_a_password_entry(mcp, app_pid, app_name):
    """A password entry keeps `text_field` and carries `states.password`."""
    if app_name not in PASSWORD_APPS:
        pytest.skip(f"the {app_name} test app shows no password entry")
    result = mcp.call_tool(
        "find", {"pid": app_pid, "selector": 'text_field[password="true"]'}
    )["result"]
    assert result["isError"] is False, result["content"]
    matches = result["structuredContent"]["matches"]
    assert [m.get("name") for m in matches] == ["Password"], matches
    assert matches[0]["role"] == "text_field"
    assert matches[0]["states"]["password"] is True
    plain = mcp.call_tool(
        "find", {"pid": app_pid, "selector": 'text_field[name="Search"]'}
    )["result"]["structuredContent"]["matches"]
    assert plain, "the Search field must be found"
    assert "password" not in plain[0]["states"], plain[0]


def test_the_environment_withholds_a_password(
    entry_point, app_pid, app_name, monkeypatch
):
    """``XA11Y_PROTECTED_CONTENT_READS=0`` in the server's environment."""
    if app_name not in PASSWORD_APPS:
        pytest.skip(f"the {app_name} test app shows no password entry")
    monkeypatch.setenv("XA11Y_PROTECTED_CONTENT_READS", "0")
    session = McpSession(entry_point)
    try:
        session.request(
            "init", "initialize", {"protocolVersion": LEGACY_VERSION, "capabilities": {}}
        )
        session.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        result = session.call_tool(
            "find", {"pid": app_pid, "selector": 'text_field[content_withheld="true"]'}
        )["result"]
    finally:
        session.kill()
    assert result["isError"] is False, result["content"]
    matches = result["structuredContent"]["matches"]
    assert [m.get("name") for m in matches] == ["Password"], matches
    assert matches[0]["states"]["content_withheld"] is True
    assert "value" not in matches[0], matches[0]


# Apps whose text field shows the hint "Type here..." as a platform
# placeholder. UIA has no placeholder property, so Windows reports none.
PLACEHOLDER_APPS = {"cocoa", "gtk", "tauri", "electron"}


def test_find_returns_the_placeholder(mcp, app_pid, app_name):
    """A match carries its placeholder, and the selector attribute finds it."""
    if app_name not in PLACEHOLDER_APPS or sys.platform == "win32":
        pytest.skip(f"the {app_name} test app reports no placeholder here")
    result = mcp.call_tool(
        "find", {"pid": app_pid, "selector": 'text_field[placeholder="Type here..."]'}
    )["result"]
    assert result["isError"] is False, result["content"]
    matches = result["structuredContent"]["matches"]
    assert [m.get("placeholder") for m in matches] == ["Type here..."], matches


def test_find_says_why_a_scrolled_out_element_is_hidden(mcp, app_pid, app_name):
    """`states.hidden_reason` names why a match is hidden, and is absent on a
    visible one (#590). Only the WinForms app has a scrolled-out control."""
    if app_name != "winforms":
        pytest.skip("only the WinForms app has a scrolled-out control")
    states = {}
    for name in ("Long Entry 1", "Long Entry 10"):
        result = mcp.call_tool("find", {"pid": app_pid, "selector": f'[name="{name}"]'})[
            "result"
        ]
        assert result["isError"] is False, result["content"]
        states[name] = result["structuredContent"]["matches"][0]["states"]
    assert states["Long Entry 10"].get("hidden_reason") == "scrolled_out", states
    assert "hidden_reason" not in states["Long Entry 1"], states


def test_bounds_and_center_are_reported_together_or_not_at_all(mcp, app_pid):
    """The handler inserts both from one `Option`, so neither can appear alone.

    Checked across every button the app has, chrome included, which is the
    part the named lookup above deliberately does not reach.
    """
    structured = mcp.call_tool("find", {"pid": app_pid, "selector": "button"})["result"][
        "structuredContent"
    ]
    assert structured["match_count"] >= 1
    if not _element_bounds_are_pointer_targets():
        assert "center_unavailable" in structured, structured
        assert all("center" not in m for m in structured["matches"]), structured
        return
    for match in structured["matches"]:
        assert ("bounds" in match) == ("center" in match), match
        if "bounds" not in match:
            continue
        bounds, center = match["bounds"], match["center"]
        assert center["x"] == bounds["x"] + bounds["width"] // 2, match
        assert center["y"] == bounds["y"] + bounds["height"] // 2, match


def test_an_action_by_ref_reaches_the_element_find_returned(mcp, app_pid):
    """Refs (#481): a match's `ref` acts on exactly that element, with no wait
    and no re-resolution, and `text`/`table` take one the same way."""
    found = mcp.call_tool("find", {"pid": app_pid, "selector": "button", "limit": 1})["result"]
    assert found["isError"] is False, found["content"]
    match = found["structuredContent"]["matches"][0]
    reference = match["ref"]
    assert reference.startswith("c") and ":" in reference, match
    pressed = mcp.call_tool("action", {"action": "focus", "ref": reference})["result"]
    if pressed["isError"]:
        # The platform may refuse to focus the button (egui on Windows fails
        # UIA SetFocus with a platform error). That still shows the ref
        # reached an element; a failure of the ref itself is one of these.
        assert pressed["structuredContent"]["kind"] not in {
            "element_stale",
            "ref_expired",
            "invalid_arguments",
        }, pressed
    else:
        assert pressed["structuredContent"] == {"ok": True, "action": "focus", "ref": reference}
    tree = mcp.call_tool("tree", {"pid": app_pid, "max_depth": 1})["result"]
    assert tree["structuredContent"]["tree"]["ref"].startswith("c")


def test_find_respects_its_limit_and_flags_the_truncation(mcp, app_pid):
    structured = mcp.call_tool(
        "find", {"pid": app_pid, "selector": "*", "limit": 1}
    )["result"]["structuredContent"]
    assert structured["returned"] == 1
    if structured["match_count"] > 1:
        assert structured["truncated"] is True


def test_element_payloads_omit_the_platform_blob(mcp, app_pid):
    """`raw` and `handle` are large and meaningless to a model."""
    structured = mcp.call_tool(
        "find", {"pid": app_pid, "selector": "button", "limit": 1}
    )["result"]["structuredContent"]
    first = structured["matches"][0]
    assert "raw" not in first
    assert "handle" not in first


def test_a_failed_lookup_is_a_tool_error_carrying_its_diagnosis(mcp, app_pid):
    """Tenet 6 reaching the model: the retry should be informed, not a guess."""
    response = mcp.call_tool(
        "find", {"pid": app_pid, "selector": 'button[name="DefinitelyNotHere"]'}
    )
    assert "error" not in response, "a model can fix this, so it must be a tool error"
    result = response["result"]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["tool"] == "find"
    assert structured["kind"] in {"no_match", "timeout"}
    assert structured["message"]


def test_a_missing_argument_comes_back_as_a_fixable_tool_error(mcp):
    result = mcp.call_tool("find", {"app": "whatever"})["result"]
    assert result["isError"] is True
    assert "selector" in result["structuredContent"]["message"]


def test_a_bad_key_name_names_the_key_it_rejected(mcp):
    result = mcp.call_tool("key", {"key": "NotAKey"})["result"]
    assert result["isError"] is True
    assert "NotAKey" in result["structuredContent"]["message"]


def test_a_partial_screenshot_region_is_rejected(mcp):
    """Three of four coordinates means a region was intended, not the screen."""
    result = mcp.call_tool("screenshot", {"x": 0, "y": 0, "width": 10})["result"]
    assert result["isError"] is True
    assert "height" in result["structuredContent"]["message"]


# ── Screenshot annotation ────────────────────────────────────────────────────
#
# `annotate` opts the capture into the accessibility tree: each selector is one
# group of boxes, and the legend maps every box back to a selector that acts on
# it. Without it the result is what it was before the feature existed, which is
# the first thing asserted below.
#
# Argument validation happens before any capture and before any tree read, so
# the refusal tests need neither a display nor capture permission.

# `xa11y::MAX_ANNOTATIONS`. Not a copy of the constant but the assertion
# against it: the tool description quotes the same number, and a cap the
# description misstates is worse than no cap.
ANNOTATION_CAP = 100

# Failures that mean this session cannot capture pixels at all, rather than
# anything about the tool: no compositor or X11 display on Linux, no Screen
# Recording grant on macOS.
CAPTURE_UNAVAILABLE = {"unsupported", "permission_denied", "platform"}


def _screenshot(mcp, arguments: dict) -> dict:
    """A capture, skipped rather than failed when the session cannot take one."""
    result = mcp.call_tool("screenshot", arguments)["result"]
    if result["isError"]:
        structured = result["structuredContent"]
        if structured["kind"] in CAPTURE_UNAVAILABLE:
            pytest.skip(f"screen capture unavailable here: {structured['message']}")
        pytest.fail(f"screenshot {arguments} failed: {structured}")
    return result


def _screenshot_tool(mcp) -> dict:
    tools = {t["name"]: t for t in mcp.request(1, "tools/list")["result"]["tools"]}
    return tools["screenshot"]


def test_the_screenshot_tool_takes_annotation_selectors_and_a_target(mcp):
    schema = _screenshot_tool(mcp)["inputSchema"]
    properties = schema["properties"]
    assert properties["annotate"]["type"] == "array"
    assert properties["annotate"]["items"]["type"] == "string"
    # The shared target properties rather than a second set of definitions.
    # The `shell` enum is the tell: one place derives it from
    # `ShellSurfaceKind::ALL`.
    assert set(properties["shell"]["enum"]) == SHELL_KINDS
    assert {"app", "pid"} <= properties.keys()
    # Region arguments are untouched, and a plain capture still takes no
    # arguments at all.
    assert {"x", "y", "width", "height"} <= properties.keys()
    assert schema["required"] == []


def test_the_screenshot_tool_states_the_annotation_contract(mcp):
    """Every claim here is one a model would otherwise pay calls to discover."""
    description = _screenshot_tool(mcp)["description"]
    assert "no accessibility tree gets no annotations" in description
    assert "`B7` is the seventh match" in description, "spell the tag format out"
    assert ":nth(n)" in description, "and say what the number is for"
    assert "legend[i].selector" in description, "the round trip is the point"
    assert f"At most {ANNOTATION_CAP} elements" in description
    assert "`truncated` counts" in description
    # And that a target does nothing on its own, which the handler enforces in
    # `test_a_target_without_annotate_is_refused_rather_than_captured_full_screen`.
    assert "A target passed without `annotate` is refused" in description


def test_annotating_without_a_target_names_the_arguments_that_fix_it(mcp):
    """Selectors need a tree to resolve against, and the fix is not guessable."""
    result = mcp.call_tool("screenshot", {"annotate": ["button"]})["result"]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "invalid_arguments"
    message = structured["message"]
    assert "annotate" in message, message
    for key in ('"app"', '"pid"', '"shell"'):
        assert key in message, f"{key} must be offered: {message}"
    assert "--" not in message, f"no flags exist on this surface: {message}"


def test_a_partial_screenshot_region_is_still_rejected_when_annotating(mcp):
    """Arguments are read before the target, so the answer is the fixable one."""
    result = mcp.call_tool(
        "screenshot",
        {"x": 0, "y": 0, "width": 10, "annotate": ["button"], "pid": 1},
    )["result"]
    assert result["isError"] is True
    assert "height" in result["structuredContent"]["message"]


def test_annotate_entries_must_be_selector_strings(mcp):
    """The SDK sends whatever it is handed, so the handler is the only check."""
    for arguments, expected in (
        ({"annotate": [""], "pid": 1}, "must not be empty"),
        ({"annotate": [7], "pid": 1}, "selector strings"),
        ({"annotate": "button", "pid": 1}, "must be an array"),
    ):
        result = mcp.call_tool("screenshot", arguments)["result"]
        assert result["isError"] is True, arguments
        structured = result["structuredContent"]
        assert structured["kind"] == "invalid_arguments", arguments
        assert expected in structured["message"], structured["message"]


def test_a_target_without_annotate_is_refused_rather_than_captured_full_screen(mcp):
    """A target is read only to resolve `annotate` selectors.

    Each of these used to return a full-screen capture and report success, so
    the model that asked to target an application had no way to tell that its
    argument did nothing. The last pair also contradicted the `shell`
    property's own promise that passing it with `app` is refused.
    """
    for arguments, named in (
        ({"pid": 1}, ('"pid"',)),
        ({"app": "Calculator"}, ('"app"',)),
        ({"shell": "taskbar"}, ('"shell"',)),
        ({"app": "Calculator", "shell": "taskbar"}, ('"app"', '"shell"')),
        ({"pid": 1, "x": 0, "y": 0, "width": 40, "height": 30}, ('"pid"',)),
        # An empty `annotate` is the plain-capture path too.
        ({"annotate": [], "pid": 1}, ('"pid"',)),
    ):
        result = mcp.call_tool("screenshot", arguments)["result"]
        assert result["isError"] is True, arguments
        structured = result["structuredContent"]
        assert structured["kind"] == "invalid_arguments", arguments
        message = structured["message"]
        for key in named:
            assert key in message, f"{arguments}: {key} unnamed in {message}"
        assert "annotate" in message, message
        assert "plain capture" in message, message


def test_a_plain_capture_reports_only_the_image(mcp):
    """Without `annotate`, nothing about the result changed."""
    result = _screenshot(mcp, {"x": 0, "y": 0, "width": 40, "height": 30})
    assert set(result["structuredContent"]) == {"width", "height", "scale", "bytes"}
    assert [c["type"] for c in result["content"]] == ["image", "text"]


def test_an_annotated_capture_carries_a_legend_that_acts_on_the_boxes(mcp, app_pid):
    """The round trip the feature exists for: read a tag, act on that element."""
    result = _screenshot(mcp, {"pid": app_pid, "annotate": ["button"]})
    assert [c["type"] for c in result["content"]] == ["image", "text"], (
        "the image is still what a screenshot returns"
    )
    structured = result["structuredContent"]
    assert structured["truncated"] == 0, "one app's buttons are under the cap"
    legend = structured["legend"]
    if not legend:
        pytest.skip(f"no button here could be boxed (omitted: {structured['omitted']})")

    nths = [e["nth"] for e in legend]
    assert len(set(nths)) == len(nths), "an nth names one match"
    for entry in legend:
        assert entry["group"] == 1, entry
        assert entry["tag"] == f"A{entry['nth']}", entry
        assert entry["role"] == "button", entry
        assert len(entry["color"]) == 3, entry
        assert entry["bounds"]["width"] > 0 and entry["bounds"]["height"] > 0, entry

    # The legend's selector must be one the other tools accept unchanged,
    # against the same target.
    selector = legend[0]["selector"]
    found = mcp.call_tool("find", {"pid": app_pid, "selector": selector})["result"]
    assert found["isError"] is False, found["structuredContent"]
    assert found["structuredContent"]["match_count"] == 1, selector


def test_a_second_selector_is_a_second_group_lettered_b(mcp, app_pid):
    """And two groups matching one element get two boxes, not one.

    Deduplicating them would drop a group's membership, which is exactly what
    the caller asked for by passing the selector twice.
    """
    structured = _screenshot(mcp, {"pid": app_pid, "annotate": ["button", "button"]})[
        "structuredContent"
    ]
    legend = structured["legend"]
    if not legend:
        pytest.skip("no button here could be boxed")
    by_group = {1: [], 2: []}
    for entry in legend:
        assert entry["group"] in by_group, entry
        by_group[entry["group"]].append(entry)
    assert by_group[1] and by_group[2], "the same selector twice is two groups"
    first = [e["nth"] for e in by_group[1]]
    second = [e["nth"] for e in by_group[2]]
    if structured["truncated"] == 0:
        assert first == second, "each element is boxed once per group"
    else:
        # The cap counts matches across groups, so it cuts the second group
        # short: on Windows, Tauri's button count includes WebView2's own
        # chrome, and twice that passes the cap. What survives is still the
        # same elements as the first group's, in the same order.
        assert second == first[: len(second)], (first, second)
    assert all(e["tag"].startswith("A") for e in by_group[1])
    assert all(e["tag"].startswith("B") for e in by_group[2])


def test_the_legend_is_capped_and_says_when_the_cap_bit(mcp, app_pid):
    """Bounded results: `*` over a real tree must not dump the whole app."""
    structured = _screenshot(mcp, {"pid": app_pid, "annotate": ["*"]})["structuredContent"]
    described = len(structured["legend"]) + len(structured["omitted"])
    assert described <= ANNOTATION_CAP, "the legend is a bounded result"
    if structured["truncated"] > 0:
        assert described == ANNOTATION_CAP, "the cap is what stopped it, so say so"


def test_action_presses_a_button(mcp, app_pid):
    """By name, because an ordinal does not say which control it lands on.

    `button` alone is what `test_action_refuses_a_selector_that_matches_several`
    now forbids, but `button:nth(1)` is not the fix: document order on Windows
    starts with the title bar, so it pressed `Restore` / `Maximize` / `Close`
    rather than anything the app owns. That took the window out of the
    accessibility tree and every later test in the run with it, including two
    in `test_tree.py` that have nothing to do with MCP.

    On Electron it landed on Chromium's own chrome instead, whose buttons
    report `Action press not supported on button`.

    On Tauri it was worse than a failure. The app's first button navigates to
    `input-events.html`, a page carrying none of the widgets, so pressing it
    made every later test skip for want of a slider or a check box and the
    cell reported success while covering almost nothing.

    Every test app has an `OK` button, and `test_actions.py` already presses
    it by name through the CLI on every one of them — naming it is also what
    the `action` tool tells a model to do.
    """
    selector = 'button[name="OK"]'
    result = mcp.call_tool(
        "action", {"pid": app_pid, "action": "press", "selector": selector}
    )["result"]
    assert result["isError"] is False, result["content"]
    assert result["structuredContent"]["ok"] is True
    assert result["structuredContent"]["selector"] == selector


def test_action_refuses_a_selector_that_matches_several(mcp, app_pid):
    """The schema promises exactly one match, so acting on the first is a bug.

    An agent that writes `button[name*="Save"]` against an app with "Save" and
    "Save As" pressed the wrong one and was told `ok: true`.
    """
    found = mcp.call_tool("find", {"pid": app_pid, "selector": "button"})["result"]
    total = found["structuredContent"]["match_count"]
    if total < 2:
        pytest.skip("the app under test has fewer than two buttons")

    result = mcp.call_tool(
        "action", {"pid": app_pid, "action": "press", "selector": "button"}
    )["result"]
    assert result["isError"] is True, "acting on the first of several is the defect"
    structured = result["structuredContent"]
    assert structured["kind"] == "ambiguous_selector"
    assert structured["match_count"] == total
    # Refused before anything was dispatched, so a retry cannot double-apply.
    assert structured["delivery"] == "not_delivered"
    candidates = structured["diagnosis"]["candidates"]
    assert candidates, "without the candidates the caller has to go find them again"
    # Both recoveries have to be readable off the message alone: clients on the
    # oldest revision this server speaks get no structuredContent at all.
    assert ":nth(n)" in structured["message"]
    assert "[name=" in structured["message"]


def test_a_refused_ambiguous_selector_lists_what_it_matched(mcp, app_pid):
    """The candidate list must be the way out, not just proof of the problem."""
    found = mcp.call_tool("find", {"pid": app_pid, "selector": "button"})["result"]
    if found["structuredContent"]["match_count"] < 2:
        pytest.skip("the app under test has fewer than two buttons")
    names = [m.get("name") for m in found["structuredContent"]["matches"] if m.get("name")]
    # A name shared by two buttons would be ambiguous in its own right, which
    # is a different case from the one under test.
    unique = [n for n in names if names.count(n) == 1 and '"' not in n]
    if not unique:
        pytest.skip("the app's buttons have no distinct names")

    result = mcp.call_tool(
        "action", {"pid": app_pid, "action": "press", "selector": "button"}
    )["result"]
    candidates = " ".join(result["structuredContent"]["diagnosis"]["candidates"])
    assert unique[0] in candidates, candidates

    # And the selector the candidate list points at is one the tool accepts.
    narrowed = mcp.call_tool(
        "action",
        {"pid": app_pid, "action": "focus", "selector": f'button[name="{unique[0]}"]'},
    )["result"]
    if narrowed["isError"]:
        # `focus` is advisory and not every AT bridge implements it; what must
        # not come back is a second complaint about the selector.
        assert narrowed["structuredContent"]["kind"] != "ambiguous_selector"


def test_find_says_what_it_did_see_when_nothing_matched(mcp, app_pid):
    """`find` is the tool whose whole job is finding things.

    Its miss used to be `{"kind": "no_match", "message": "no elements matched
    selector: ..."}` and nothing else, while `action`'s carried candidates and
    a scope snapshot for the same typo.
    """
    selector = 'button[name="Sbumit"]'
    result = mcp.call_tool("find", {"pid": app_pid, "selector": selector})["result"]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "no_match"
    diagnosis = structured["diagnosis"]
    assert diagnosis["selector"] == selector, "as a field, not only inside the prose"
    assert diagnosis["candidates"], "a miss must name the near misses it found"
    assert diagnosis["scope"], "and describe where it looked"


def test_states_are_selectable_with_the_syntax_the_schema_advertises(mcp, app_pid):
    """The advertised example was `checkbox[checked]`: wrong role, wrong syntax."""
    tools = {t["name"]: t for t in mcp.request(1, "tools/list")["result"]["tools"]}
    description = tools["find"]["inputSchema"]["properties"]["selector"]["description"]
    assert 'check_box[checked="on"]' in description
    assert "checkbox[checked]" not in description

    result = mcp.call_tool(
        "find", {"pid": app_pid, "selector": 'check_box[checked="on"]'}
    )["result"]
    if result["isError"]:
        # No checked box in this app is fine. A syntax error is not.
        assert result["structuredContent"]["kind"] == "no_match", result["structuredContent"]


def test_set_numeric_value_moves_a_slider_in_one_call(mcp, app_pid):
    """Without this verb the only route from 51 to 88 was 37 `increment` calls."""
    found = mcp.call_tool(
        "find", {"pid": app_pid, "selector": "slider:nth(1)"}
    )["result"]
    if found["isError"]:
        pytest.skip("no slider in the app under test")
    element = found["structuredContent"]["matches"][0]
    if not {"numeric_value", "min_value", "max_value"} <= element.keys():
        pytest.skip("the slider reports no numeric range")

    low, high = element["min_value"], element["max_value"]
    target = low + (high - low) * 0.75
    if abs(target - element["numeric_value"]) < 1:
        target = low + (high - low) * 0.25

    result = mcp.call_tool(
        "action",
        {
            "pid": app_pid,
            "action": "set-numeric-value",
            "selector": "slider:nth(1)",
            "value": str(target),
        },
    )["result"]
    # The tool contract, which is what this suite owns: the verb reaches the
    # provider and the call is accepted.
    assert result["isError"] is False, result["content"]

    after = mcp.call_tool("find", {"pid": app_pid, "selector": "slider:nth(1)"})["result"]
    moved = after["structuredContent"]["matches"][0]["numeric_value"]
    if moved == pytest.approx(element["numeric_value"], abs=0.001):
        # Whether the *toolkit* honours the write is a platform property, not
        # an MCP one, and it is already owned by the python suite:
        # `test_slider_set_numeric_value` is xfail(strict=False) for "WebKit2GTK
        # / WKWebView: SetCurrentValue not reliable for HTML range inputs" and
        # for Qt AT-SPI2. Accepting-then-ignoring is exactly what the `action`
        # description warns `ok: true` means, so it is not a failure here.
        pytest.skip(
            f"this toolkit accepted set-numeric-value without moving the slider "
            f"(still {moved}); see test_slider_set_numeric_value in the python suite"
        )
    assert moved == pytest.approx(target, abs=1.0)


def test_a_bad_numeric_value_is_rejected_before_anything_waits(mcp, app_pid):
    """Parsed before the first platform call, so it cannot cost the auto-wait."""
    start = time.monotonic()
    result = mcp.call_tool(
        "action",
        {
            "pid": app_pid,
            "action": "set-numeric-value",
            "selector": "slider:nth(1)",
            "value": "loud",
        },
    )["result"]
    assert result["isError"] is True
    assert result["structuredContent"]["kind"] == "invalid_arguments"
    assert "loud" in result["structuredContent"]["message"]
    assert time.monotonic() - start < 3, "a bad argument must not spend the timeout"


def test_the_action_schema_offers_the_numeric_setter(mcp):
    properties = {
        t["name"]: t["inputSchema"].get("properties", {})
        for t in mcp.request(1, "tools/list")["result"]["tools"]
    }["action"]
    assert "set-numeric-value" in properties["action"]["enum"]
    assert "set-numeric-value" in properties["value"]["description"], (
        "a verb that needs a value must say what the value looks like"
    )


def test_an_unsupported_action_is_spelled_the_way_it_must_be_typed(mcp, app_pid):
    """The enum takes `show-menu`; the failure used to say `show_menu`."""
    found = mcp.call_tool("find", {"pid": app_pid, "selector": "static_text"})["result"]
    if found["isError"]:
        pytest.skip("no static text in the app under test")

    result = mcp.call_tool(
        "action", {"pid": app_pid, "action": "show-menu", "selector": "static_text:nth(1)"}
    )["result"]
    if not result["isError"]:
        pytest.skip("show-menu is supported on this element")
    structured = result["structuredContent"]
    if structured["kind"] != "action_not_supported":
        pytest.skip(f"show-menu failed as {structured['kind']}, not as unsupported")
    assert "show_menu" not in structured["message"], structured["message"]
    assert "show-menu" in structured["message"]


def test_a_missing_target_is_named_in_the_tools_own_vocabulary(mcp):
    """`--app` and `--pid` are CLI flags; an MCP caller passes `app` and `pid`."""
    result = mcp.call_tool("find", {"selector": "button"})["result"]
    assert result["isError"] is True
    message = result["structuredContent"]["message"]
    assert '"app"' in message and '"pid"' in message, message
    assert "--" not in message, f"no flags exist on this surface: {message}"


# ── Cross-entry-point parity ─────────────────────────────────────────────────


def test_all_entry_points_expose_the_same_tools():
    """The claim this suite exists for: one implementation, three launchers."""
    listings = {}
    for name, command in ENTRY_POINTS.items():
        session = McpSession(command)
        try:
            session.request(1, "initialize", {"protocolVersion": LEGACY_VERSION})
            listings[name] = session.request(2, "tools/list")["result"]["tools"]
        finally:
            session.kill()

    reference_name, reference = next(iter(listings.items()))
    for name, tools in listings.items():
        assert tools == reference, (
            f"the {name} entry point serves a different tool list than {reference_name}"
        )


def test_all_entry_points_report_the_same_version():
    versions = {}
    for name, command in ENTRY_POINTS.items():
        session = McpSession(command)
        try:
            result = session.request(1, "initialize", {"protocolVersion": LEGACY_VERSION})
            versions[name] = result["result"]["serverInfo"]["version"]
        finally:
            session.kill()
    assert len(set(versions.values())) == 1, f"version drift across launchers: {versions}"


# ── Exit codes ───────────────────────────────────────────────────────────────


def _run(command: list[str], *args: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [*command, *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
    )


def test_usage_errors_exit_two_from_every_launcher(entry_point):
    """The documented contract used to hold only for the Rust binary.

    The Python console script mapped every failure to 1, so `xa11y find`
    with a bad flag was indistinguishable from a real operation failure.
    """
    result = _run(entry_point, "mcp", "--not-a-flag")
    assert result.returncode == 2, result.stderr
    assert "usage error:" in result.stderr


@pytest.mark.parametrize(
    "args, needle",
    [
        (["--range", "0,2", "--value", "0,2"], "not both"),
        (["--range", "5,2"], "must not exceed"),
        (["--range", "x"], "--range"),
        ([], "requires a range"),
    ],
)
def test_select_text_range_mistakes_exit_two_before_any_lookup(
    entry_point, args, needle
):
    """`--range` mirrors MCP's `start` / `end`, validated before the app is."""
    result = _run(
        entry_point,
        "action",
        "select-text",
        "text_field",
        "--app",
        "NoSuchApplicationHere",
        *args,
    )
    assert result.returncode == 2, result.stderr
    assert needle in result.stderr, result.stderr


def test_range_on_another_action_is_a_usage_error(entry_point):
    result = _run(
        entry_point,
        "action",
        "press",
        "button",
        "--app",
        "NoSuchApplicationHere",
        "--range",
        "0,2",
    )
    assert result.returncode == 2, result.stderr
    assert "applies only to select-text" in result.stderr, result.stderr


@pytest.mark.parametrize(
    "verb, flag, given, readers",
    [
        ("press", "--value", "x", "set-value, set-numeric-value, type-text, select-text"),
        ("set-value", "--at", "1,2", "move-to"),
        ("move-to", "--size", "640,480", "resize-to"),
        ("type-text", "--range", "0,2", "select-text"),
    ],
)
def test_a_flag_the_verb_does_not_read_exits_two_naming_its_verbs(
    entry_point, verb, flag, given, readers
):
    """An ignored flag used to be dropped, so `press --value x` just pressed."""
    result = _run(
        entry_point,
        "action",
        verb,
        "button",
        "--app",
        "NoSuchApplicationHere",
        flag,
        given,
    )
    assert result.returncode == 2, result.stderr
    assert f"{flag} applies only to {readers}, not {verb}" in result.stderr, result.stderr


def test_an_unknown_tree_detail_exits_two_before_any_lookup(entry_point):
    result = _run(
        entry_point, "tree", "--app", "NoSuchApplicationHere", "--detail", "text,styles"
    )
    assert result.returncode == 2, result.stderr
    assert "styles" in result.stderr and "relations" in result.stderr, result.stderr


def test_usage_errors_are_not_double_prefixed(entry_point):
    result = _run(entry_point, "mcp", "--not-a-flag")
    assert "error: usage error:" not in result.stderr, "one prefix, not two"


def test_operation_failures_exit_one_from_every_launcher(entry_point):
    result = _run(entry_point, "find", "button", "--app", "NoSuchApplicationHere")
    assert result.returncode == 1, result.stderr


def test_success_exits_zero_from_every_launcher(entry_point):
    result = _run(entry_point, "apps")
    assert result.returncode == 0, result.stderr


# ── `xa11y shell` and `--shell` targeting ────────────────────────────────────


def test_shell_lists_surfaces_in_tab_separated_columns(entry_point):
    """`KIND\\tPID\\tNAME`, the same column contract `xa11y apps` keeps."""
    result = _run(entry_point, "shell")
    assert result.returncode == 0, result.stderr
    lines = [line for line in result.stdout.splitlines() if line]
    if lines == ["No shell surfaces found."]:
        # An empty listing is a real answer on a desktop that owns no shell
        # UI, and a regression on one that does — so it is checked, not
        # returned past (issue #383).
        _assert_shell_ui_is_listed([])
        return
    for line in lines:
        kind, pid, name = line.split("\t")
        assert kind in SHELL_KINDS, line
        assert pid == "-" or pid.isdigit(), line
        assert name, line
    _assert_shell_ui_is_listed([{"kind": line.split("\t")[0]} for line in lines])


def test_shell_and_app_are_mutually_exclusive_from_every_launcher(entry_point):
    """Two targets is a malformed invocation, so exit 2 rather than picking one."""
    result = _run(entry_point, "tree", "--shell", "taskbar", "--app", "NoSuchApplicationHere")
    assert result.returncode == 2, result.stdout
    assert "usage error:" in result.stderr
    assert "--shell" in result.stderr and "--app" in result.stderr


def test_an_unknown_shell_kind_is_a_usage_error_listing_the_kinds(entry_point):
    result = _run(entry_point, "find", "button", "--shell", "task_bar")
    assert result.returncode == 2, result.stdout
    assert "task_bar" in result.stderr
    for kind in SHELL_KINDS:
        assert kind in result.stderr, result.stderr


def test_a_missing_shell_surface_is_an_operation_failure_not_a_usage_error(entry_point):
    """The invocation was well-formed; the surface simply is not on screen.

    Targets the kind this backend cannot classify, so the exit code being
    tested comes from a miss that every runner reproduces rather than from
    whichever kinds this desktop happens to be short of.
    """
    listing = _run(entry_point, "shell")
    assert listing.returncode == 0, listing.stderr
    present = {
        line.split("\t")[0] for line in listing.stdout.splitlines() if "\t" in line
    }
    assert IMPOSSIBLE_SHELL_KIND not in present, listing.stdout

    result = _run(entry_point, "find", "*", "--shell", IMPOSSIBLE_SHELL_KIND)
    assert result.returncode == 1, result.stdout
    assert IMPOSSIBLE_SHELL_KIND in result.stderr, result.stderr


# ── Event subscriptions ──────────────────────────────────────────────────────
#
# The lifecycle is protocol, not platform: a handle is issued, resolves while
# it is open, and stops resolving once it is closed. Those tests assert
# strictly everywhere.
#
# Whether an event *arrives* is a platform question. Bridge delivery for
# programmatic actions is unreliable on several app/platform combinations —
# tests/suites/python/test_events.py documents which — so a bare "an event
# shows up" assertion would flake, and an xfail around it would assert
# nothing in either direction.
#
# The way out is a control. xa11y's own subscription, from this process,
# watches the same application through the same bridge, and the test compares
# the two: an event the library received and the MCP registry did not is a
# defect in this layer, which is the only defect this layer can have. When the
# bridge delivers to neither, there was nothing to carry and the test says so.

TEST_APP = os.environ.get("XA11Y_TEST_APP", "tauri")

# Longest the two subscribers are given to see the same action. Generous
# because it is a failure deadline, not a wait: a delivering bridge answers in
# well under a second.
EVENT_DEADLINE = 15.0


@pytest.fixture
def subscription(mcp, app_pid):
    """An open subscription on the test app, closed however the test ends."""
    started = mcp.call_tool("events_start", {"pid": app_pid})["result"]
    assert started["isError"] is False, started["content"]
    handle = started["structuredContent"]["subscription_id"]
    try:
        yield handle
    finally:
        mcp.call_tool("events_stop", {"subscription_id": handle}, id_=98)


def test_events_start_hands_out_a_handle_with_its_limits(mcp, app_pid):
    """A model has to know the buffer size and the retention to poll sanely."""
    started = mcp.call_tool("events_start", {"pid": app_pid})["result"]
    assert started["isError"] is False, started["content"]
    structured = started["structuredContent"]
    assert structured["subscription_id"]
    assert structured["pid"] == app_pid
    assert structured["kinds"] is None, "no filter means every kind"
    assert structured["buffer_capacity"] > 0
    assert structured["expires_after_ms"] > 0
    mcp.call_tool(
        "events_stop", {"subscription_id": structured["subscription_id"]}, id_=98
    )


def test_an_idle_poll_is_an_empty_result_not_a_failure(mcp, subscription):
    """An empty `events` must not read as a broken subscription."""
    result = mcp.call_tool("events_poll", {"subscription_id": subscription})["result"]
    assert result["isError"] is False, result["content"]
    structured = result["structuredContent"]
    assert structured["subscription_id"] == subscription
    assert isinstance(structured["events"], list)
    assert structured["dropped"] == 0
    assert structured["live"] is True, "the application is still running"


def test_a_blocking_poll_returns_within_its_timeout(mcp, subscription):
    """The cap exists because the session loop handles one message at a time."""
    start = time.monotonic()
    result = mcp.call_tool(
        "events_poll", {"subscription_id": subscription, "timeout_ms": 500}
    )["result"]
    elapsed = time.monotonic() - start
    assert result["isError"] is False, result["content"]
    # Bounded near the value under test, not near the server's 15s cap: at
    # `< 20` a handler that ignored `timeout_ms` entirely and slept the maximum
    # would have passed, which is the whole of what this test is checking.
    # The headroom is for process scheduling on a loaded CI runner, not for a
    # different timeout being honoured.
    assert elapsed < 5, f"a 500ms poll took {elapsed:.1f}s"


def test_a_stopped_handle_reports_expiry_rather_than_a_generic_miss(mcp, app_pid):
    """The two misses have different recoveries, so they are different kinds."""
    started = mcp.call_tool("events_start", {"pid": app_pid})["result"]
    handle = started["structuredContent"]["subscription_id"]

    stopped = mcp.call_tool("events_stop", {"subscription_id": handle})["result"]
    assert stopped["isError"] is False, stopped["content"]
    assert stopped["structuredContent"]["stopped"] is True

    after = mcp.call_tool("events_poll", {"subscription_id": handle})["result"]
    assert after["isError"] is True
    assert after["structuredContent"]["kind"] == "subscription_expired"
    assert after["structuredContent"]["subscription_id"] == handle


def test_a_handle_that_was_never_issued_is_a_different_kind(mcp):
    result = mcp.call_tool("events_poll", {"subscription_id": "sub_nonexistent"})["result"]
    assert result["isError"] is True
    assert result["structuredContent"]["kind"] == "subscription_not_found"
    assert "live_subscriptions" in result["structuredContent"], (
        "the open handles are what a model needs to recover"
    )


def test_events_are_subscribed_per_application_not_per_surface(mcp):
    """`shell` is absent from the schema and refused with the reason."""
    schema = None
    for tool in mcp.request(1, "tools/list")["result"]["tools"]:
        if tool["name"] == "events_start":
            schema = tool["inputSchema"]
    assert schema is not None
    assert "shell" not in schema["properties"]

    result = mcp.call_tool("events_start", {"shell": "taskbar"})["result"]
    assert result["isError"] is True
    assert result["structuredContent"]["kind"] == "invalid_arguments"
    assert "per application" in result["structuredContent"]["message"]


def test_an_unknown_event_kind_is_refused_with_the_names_that_exist(mcp):
    """Accepting it would look exactly like an application that emits nothing.

    No application is named, and the answer is still about `kinds`: the
    arguments are parsed before anything reaches the accessibility layer, so a
    bad filter cannot leave a subscription open behind it.
    """
    result = mcp.call_tool(
        "events_start", {"app": "NoSuchApplicationHere", "kinds": ["focus_change"]}
    )["result"]
    assert result["isError"] is True
    assert result["structuredContent"]["kind"] == "invalid_arguments"
    assert "focus_change" in result["structuredContent"]["message"]
    assert "focus_changed" in result["structuredContent"]["message"]


@pytest.fixture
def library_subscription(app):
    """A second subscriber on the same application, from this process.

    xa11y's own subscription, opened through the library rather than through
    MCP, and living in a different process from the server's. It is the
    control for `test_an_action_reaches_a_poll_as_a_shaped_event`.
    """
    with app.subscribe() as subscription:
        yield subscription


def test_an_action_reaches_a_poll_as_a_shaped_event(
    mcp, app_pid, library_subscription
):
    """Whatever xa11y's own subscription receives, a poll has to receive too.

    Start, act, poll — the order the tool descriptions tell a model to use.
    Both subscribers are open before the action, and the assertion is
    conditional on the control rather than on the platform: if the library
    saw an event and the MCP registry did not, this layer dropped it.
    """
    started = mcp.call_tool("events_start", {"pid": app_pid})["result"]
    assert started["isError"] is False, started["content"]
    handle = started["structuredContent"]["subscription_id"]
    try:
        # `OK` is the one button every test app has, and pressing it by name
        # is what `test_action_presses_a_button` already does on all of them.
        acted = mcp.call_tool(
            "action",
            {"action": "press", "selector": 'button[name="OK"]', "pid": app_pid},
        )["result"]
        if acted["isError"]:
            pytest.skip(f"the {TEST_APP} app did not accept a press on OK: {acted}")

        library_events = []
        mcp_events = []
        deadline = time.monotonic() + EVENT_DEADLINE
        while time.monotonic() < deadline and not (library_events and mcp_events):
            event = library_subscription.try_recv()
            if event is not None:
                library_events.append(event)
            polled = mcp.call_tool(
                "events_poll", {"subscription_id": handle, "timeout_ms": 250}
            )["result"]
            assert polled["isError"] is False, polled["content"]
            structured = polled["structuredContent"]
            assert structured["dropped"] == 0, "a handful of events cannot overflow"
            mcp_events.extend(structured["events"])

        if not library_events:
            pytest.skip(
                f"the bridge delivered no event to xa11y's own subscription "
                f"either, so there was nothing for MCP to carry ({TEST_APP} on "
                f"{sys.platform}; tests/suites/python/test_events.py records "
                f"which combinations deliver)"
            )
        assert mcp_events, (
            f"xa11y's own subscription received {len(library_events)} event(s) "
            f"from this action and the MCP subscription received none"
        )

        first = mcp_events[0]
        assert first["kind"], "every event names its kind"
        assert first["sequence"] == 0, "the first event of a subscription is 0"
        assert isinstance(first["at_ms"], int)
        # The originating process as the backend reported it, which is not
        # asserted equal to `app_pid`: that is the backend's business, and a
        # disagreement there would be a finding about the provider rather than
        # about this layer.
        assert isinstance(first["pid"], int), "an event names where it came from"
        if "target" in first:
            assert first["target"]["role"], "a target is shaped like a find match"
    finally:
        mcp.call_tool("events_stop", {"subscription_id": handle}, id_=98)


# ── find with stable: true (#530) ────────────────────────────────────────────
#
# "Start slide" restarts a three-second slide of "Slide target" that ends
# where the target already rests. On the apps in SLIDE_APPS the widget is
# required, so its absence fails rather than skips (#383).

_START_SLIDE = 'button[name="Start slide"]'
_SLIDE_TARGET = 'button[name="Slide target"]'
SLIDE_APPS = {"tauri", "accesskit"}


def _session_with_timeout(entry_point, monkeypatch, seconds: str) -> McpSession:
    """A handshaken session whose server runs with this default timeout."""
    monkeypatch.setenv("XA11Y_DEFAULT_TIMEOUT", seconds)
    session = McpSession(entry_point)
    session.request(
        "init",
        "initialize",
        {
            "protocolVersion": LEGACY_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "pytest"},
        },
    )
    session.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    return session


def _stable_find(mcp, app_pid, selector: str) -> dict:
    return mcp.call_tool(
        "find", {"pid": app_pid, "selector": selector, "stable": True}
    )["result"]


def test_the_coordinate_descriptions_qualify_center_for_wayland(mcp):
    """`center` is not a click target where element bounds are not screen
    coordinates (#573), and a description that promised it everywhere would
    be a contract the handler cannot keep."""
    tools = {t["name"]: t for t in mcp.request(1, "tools/list")["result"]["tools"]}
    for name in ("find", "tree"):
        description = tools[name]["description"]
        assert "not screen coordinates" in description, name
        assert "`center_unavailable`" in description, name
        assert "`action`" in description, name
    click = tools["click"]["description"]
    assert "Wayland" in click, click
    assert "`action`" in click, click


def test_find_o_center_is_refused_or_printed_per_input_backend(entry_point, app_pid):
    """The CLI half of #573: `-o center` feeds `click --at`, so on a backend
    whose element bounds are not screen coordinates it fails (exit 1) rather
    than printing a point that is not one."""
    proc = subprocess.run(
        [*entry_point, "find", "button", "--pid", str(app_pid), "-o", "center"],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    if _element_bounds_are_pointer_targets():
        assert proc.returncode == 0, proc.stderr
        assert proc.stdout.strip(), "a match with bounds must print its center"
    else:
        assert proc.returncode == 1, (proc.returncode, proc.stdout, proc.stderr)
        assert proc.stdout == "", proc.stdout


def test_the_find_description_states_what_stable_costs_and_requires(mcp):
    """The wait and the uniqueness rule are the contract a model plans with."""
    tools = {t["name"]: t for t in mcp.request(1, "tools/list")["result"]["tools"]}
    find = tools["find"]
    assert find["inputSchema"]["properties"]["stable"]["type"] == "boolean"
    description = find["description"]
    assert "XA11Y_DEFAULT_TIMEOUT" in description
    assert "750 ms" in description
    assert "exactly one" in description
    assert "ambiguous_selector" in description


def test_stable_find_returns_the_bounds_a_slide_ends_at(
    entry_point, app_pid, app_name, monkeypatch
):
    """With stable set, find waits out the motion and reports the final bounds.

    The server runs with a 15 s default timeout, comfortably longer than the
    slide; the 1.5 s floor leaves the rest of the 3 s slide for press latency.
    """
    if app_name not in SLIDE_APPS:
        pytest.skip("this app has no sliding widget")
    mcp = _session_with_timeout(entry_point, monkeypatch, "15")
    try:
        _assert_stable_find_waits_out_a_slide(mcp, app_pid)
    finally:
        mcp.kill()


def _assert_stable_find_waits_out_a_slide(mcp, app_pid):
    probe = mcp.call_tool("find", {"pid": app_pid, "selector": _START_SLIDE})["result"]
    assert probe["isError"] is False, f"the app's Start slide button is missing: {probe}"
    rest = _stable_find(mcp, app_pid, _SLIDE_TARGET)
    assert rest["isError"] is False, rest["content"]
    rest_bounds = rest["structuredContent"]["matches"][0]["bounds"]

    pressed = mcp.call_tool(
        "action", {"pid": app_pid, "action": "press", "selector": _START_SLIDE}
    )["result"]
    assert pressed["isError"] is False, pressed["content"]
    started = time.monotonic()
    settled = _stable_find(mcp, app_pid, _SLIDE_TARGET)
    waited = time.monotonic() - started
    assert settled["isError"] is False, settled["content"]
    structured = settled["structuredContent"]
    assert structured["match_count"] == 1
    assert structured["matches"][0]["bounds"] == rest_bounds, (
        f"stable find reported mid-slide bounds after {waited:.2f}s"
    )
    assert waited >= 1.5, f"a 3 s slide cannot be proven stable in {waited:.2f}s"


def test_stable_find_refuses_a_selector_that_matches_several(mcp, app_pid):
    """Stability is a claim about one element, so several is refused."""
    result = _stable_find(mcp, app_pid, "button")
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "ambiguous_selector"
    assert structured["match_count"] >= 2
    assert structured["diagnosis"]["candidates"], "the candidates are the way out"


def test_stable_must_be_a_boolean(mcp, app_pid):
    result = mcp.call_tool(
        "find", {"pid": app_pid, "selector": "button", "stable": "yes"}
    )["result"]
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "invalid_arguments"
    assert '"stable"' in structured["message"]


def test_a_stable_find_that_never_matches_is_a_diagnosed_miss(
    entry_point, app_pid, monkeypatch
):
    """After the wait, a miss reports as `no_match`, not as a timeout."""
    session = _session_with_timeout(entry_point, monkeypatch, "0.5")
    try:
        selector = 'button[name="Sbumit"]'
        result = _stable_find(session, app_pid, selector)
    finally:
        session.kill()
    assert result["isError"] is True
    structured = result["structuredContent"]
    assert structured["kind"] == "no_match", structured
    assert structured["diagnosis"]["selector"] == selector


# ── capabilities ─────────────────────────────────────────────────────────────


def test_cli_capabilities_from_every_launcher(entry_point):
    result = _run(entry_point, "capabilities", "--platform", "macos", "window:", "action:blur")
    assert result.returncode == 0, result.stderr
    lines = result.stdout.splitlines()
    assert lines[0] == "platform: macos\tos_version: -"
    rows = [line.split("\t") for line in lines[1:]]
    assert rows[-1][0] == "action:blur"
    assert all(r[0].startswith("window:") for r in rows[:-1])
    maximize = next(r for r in rows if r[0] == "window:maximize")
    assert maximize[1] == "unsupported" and maximize[2], maximize

    args = ["capabilities", "--json", "--platform", "windows", "--os-version", "10.0.19045"]
    result = _run(entry_point, *args)
    assert result.returncode == 0, result.stderr
    body = json.loads(result.stdout)
    assert body["platform"] == "windows"
    assert body["os_version"] == "10.0.19045"
    supports = {c["support"] for c in body["capabilities"]}
    assert supports <= {"supported", "partial", "unsupported"}


def test_cli_capabilities_rejects_typos_as_usage_errors(entry_point):
    result = _run(entry_point, "capabilities", "event:menu_open")
    assert result.returncode == 2, result.stderr
    assert "event:menu_opened" in result.stderr
    result = _run(entry_point, "capabilities", "--platform", "darwin")
    assert result.returncode == 2, result.stderr


def test_capabilities_tool(mcp):
    result = mcp.call_tool(
        "capabilities", {"platform": "linux", "names": ["event:menu_opened"]}
    )["result"]
    assert not result.get("isError"), result
    structured = result["structuredContent"]
    assert structured["platform"] == "linux"
    assert structured["count"] == 1
    [menu] = structured["capabilities"]
    assert menu["support"] == "unsupported"
    assert menu["note"]

    result = mcp.call_tool("capabilities", {"names": ["event:menu_open"]})["result"]
    assert result["isError"] is True
    assert result["structuredContent"]["kind"] == "invalid_arguments"
    assert "event:menu_opened" in result["structuredContent"]["message"]
