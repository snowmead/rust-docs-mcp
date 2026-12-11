#!/usr/bin/env python3
"""Benchmark rust-docs-mcp over MCP stdio JSON-RPC.

Supports both the legacy 0.x tool surface and the 1.0 tool surface (decision 1).
Run via ./bench/run.sh or `python3 -I bench/bench.py`.
"""

import argparse
from collections import deque
import ctypes
import json
import math
import os
from pathlib import Path
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time

CRATES = {
    "serde": {
        "crate": "serde",
        "version": "1.0.230",
        "query": "Serialize",
        "prefer_path": "serde::Serialize",
    },
    "tokio": {
        "crate": "tokio",
        "version": "1.54.1",
        "query": "Runtime",
        "prefer_path": "tokio::runtime::Runtime",
    },
    "clap": {
        "crate": "clap",
        "version": "4.6.10",
        "query": "Command",
        "prefer_path": "clap::Command",
    },
    "rmcp": {
        "crate": "rmcp",
        "version": "3.13.0",
        "query": "ServerHandler",
        "prefer_path": "rmcp::ServerHandler",
    },
}

SCENARIOS = [
    ("first_use", False),
    ("search_fuzzy", True),
    ("search_preview", True),
    ("get_docs", True),
    ("get_source", True),
    ("module_structure", True),
    ("dependencies", True),
]


def _pick_key(props, *candidates):
    for key in candidates:
        if key in props:
            return key
    return candidates[0]


def build_tool_call(surface, scenario, ctx, schemas):
    """Map a logical scenario to (tool_name, arguments) for legacy or v1."""
    crate, version, query = ctx["crate"], ctx["version"], ctx["query"]

    if surface == "legacy":
        if scenario in ("first_use", "search_fuzzy"):
            return "search_items_fuzzy", {
                "crate_name": crate,
                "version": version,
                "query": query,
                "limit": 20,
            }
        if scenario == "search_preview":
            return "search_items_preview", {
                "crate_name": crate,
                "version": version,
                "pattern": query,
                "limit": 20,
            }
        if scenario == "get_docs":
            return "get_item_docs", {
                "crate_name": crate,
                "version": version,
                "item_id": ctx["item_id"],
            }
        if scenario == "get_source":
            return "get_item_source", {
                "crate_name": crate,
                "version": version,
                "item_id": ctx["item_id"],
            }
        if scenario == "module_structure":
            return "structure", {"crate_name": crate, "version": version}
        if scenario == "dependencies":
            return "get_dependencies", {"crate_name": crate, "version": version}
        raise ValueError(f"Unknown scenario: {scenario}")

    # v1 (1.0 surface per decisions.html decision 1 & mcp.md)
    if scenario in ("first_use", "search_fuzzy", "search_preview"):
        tool = "search_items"
        props = schemas.get(tool, {})
        args = {
            _pick_key(props, "crate", "crate_name"): crate,
            "version": version,
            _pick_key(props, "query", "pattern"): query,
            "limit": 20,
        }
        if scenario == "search_preview" and "mode" in props:
            args["mode"] = "exact"
        return tool, args

    if scenario in ("get_docs", "get_source"):
        tool = "get_item"
        props = schemas.get(tool, {})
        section = "docs" if scenario == "get_docs" else "source"
        args = {
            _pick_key(props, "crate", "crate_name"): crate,
            "version": version,
        }
        if "path" in props or "items" not in props:
            args[_pick_key(props, "path", "item_path")] = ctx["item_path"]
        else:
            args["items"] = [ctx["item_path"]]
        if "include" in props:
            args["include"] = [section]
        return tool, args

    if scenario in ("module_structure", "dependencies"):
        tool = "crate_overview"
        props = schemas.get(tool, {})
        section = "structure" if scenario == "module_structure" else "deps"
        args = {
            _pick_key(props, "crate", "crate_name"): crate,
            "version": version,
        }
        if "sections" in props:
            args["sections"] = [section]
        return tool, args

    raise ValueError(f"Unknown scenario: {scenario}")


class _RUsageInfoV2(ctypes.Structure):
    _fields_ = [
        ("ri_uuid", ctypes.c_uint8 * 16),
        ("ri_user_time", ctypes.c_uint64),
        ("ri_system_time", ctypes.c_uint64),
        ("ri_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_interrupt_wkups", ctypes.c_uint64),
        ("ri_pageins", ctypes.c_uint64),
        ("ri_wired_size", ctypes.c_uint64),
        ("ri_resident_size", ctypes.c_uint64),
        ("ri_phys_footprint", ctypes.c_uint64),
        ("ri_proc_start_abstime", ctypes.c_uint64),
        ("ri_proc_exit_abstime", ctypes.c_uint64),
        ("ri_child_user_time", ctypes.c_uint64),
        ("ri_child_system_time", ctypes.c_uint64),
        ("ri_child_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_child_interrupt_wkups", ctypes.c_uint64),
        ("ri_child_pageins", ctypes.c_uint64),
        ("ri_child_elapsed_abstime", ctypes.c_uint64),
        ("ri_diskio_bytesread", ctypes.c_uint64),
        ("ri_diskio_byteswritten", ctypes.c_uint64),
    ]


_LIBPROC = None
if sys.platform == "darwin":
    try:
        _LIBPROC = ctypes.CDLL("/usr/lib/libproc.dylib")
    except OSError:
        _LIBPROC = None


def read_rss_bytes(pid):
    """Return current RSS of pid in bytes, or None if unavailable."""
    if _LIBPROC is not None:
        info = _RUsageInfoV2()
        if _LIBPROC.proc_pid_rusage(pid, 2, ctypes.byref(info)) == 0:
            return int(info.ri_resident_size)
        return None
    status_path = f"/proc/{pid}/status"
    if os.path.exists(status_path):
        try:
            with open(status_path, "r", encoding="utf-8") as f:
                for line in f:
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1]) * 1024
        except OSError:
            return None
    return None


class RssSampler:
    """Background RSS sampler for per-scenario peak RSS."""

    def __init__(self, pid, interval=0.01):
        self.pid = pid
        self.interval = interval
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._peak = 0
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self):
        self.sample_now()
        self._thread.start()

    def sample_now(self):
        rss = read_rss_bytes(self.pid)
        if rss is not None:
            with self._lock:
                if rss > self._peak:
                    self._peak = rss

    def reset_window(self):
        rss = read_rss_bytes(self.pid) or 0
        with self._lock:
            self._peak = rss

    def peak_bytes(self):
        self.sample_now()
        with self._lock:
            return self._peak

    def _run(self):
        while not self._stop.is_set():
            self.sample_now()
            self._stop.wait(self.interval)

    def stop(self):
        self._stop.set()
        self._thread.join(timeout=1.0)


class McpStdioClient:
    """Minimal newline-delimited JSON-RPC 2.0 client over stdio."""

    def __init__(self, binary, cache_dir):
        self.proc = subprocess.Popen(
            [binary, "--cache-dir", str(cache_dir)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self.pid = self.proc.pid
        self._next_id = 0
        self._stdout_q = queue.Queue()
        self._stderr_tail = deque(maxlen=50)
        self._closed = False
        self.max_rss_bytes = 0

        self._out_t = threading.Thread(target=self._read_stdout, daemon=True)
        self._err_t = threading.Thread(target=self._read_stderr, daemon=True)
        self._out_t.start()
        self._err_t.start()

    def _read_stdout(self):
        try:
            for line in self.proc.stdout:
                line = line.strip()
                if line:
                    self._stdout_q.put(line)
        finally:
            self._stdout_q.put(None)

    def _read_stderr(self):
        for line in self.proc.stderr:
            self._stderr_tail.append(line.rstrip("\n"))

    def send(self, obj):
        self.proc.stdin.write(json.dumps(obj) + "\n")
        self.proc.stdin.flush()

    def request(self, method, params=None, timeout=120.0):
        self._next_id += 1
        req_id = self._next_id
        payload = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            payload["params"] = params
        self.send(payload)

        deadline = time.monotonic() + timeout
        while True:
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise TimeoutError(f"Timeout ({timeout}s) waiting for {method}")
            try:
                raw = self._stdout_q.get(timeout=rem)
            except queue.Empty:
                raise TimeoutError(f"Timeout ({timeout}s) waiting for {method}")
            if raw is None:
                tail = " | ".join(list(self._stderr_tail)[-5:])
                raise RuntimeError(f"Server closed stdout during {method}: {tail}")
            try:
                msg = json.loads(raw)
            except json.JSONDecodeError:
                continue
            # Respond to server-initiated ping if any; ignore notifications
            if msg.get("id") == req_id and ("result" in msg or "error" in msg):
                return msg
            if "id" in msg and msg.get("method") == "ping":
                self.send({"jsonrpc": "2.0", "id": msg["id"], "result": {}})

    def initialize(self):
        resp = self.request(
            "initialize",
            {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "rust-docs-mcp-bench", "version": "0.1.0"},
            },
            timeout=30.0,
        )
        if "error" in resp:
            raise RuntimeError(f"initialize failed: {resp['error']}")
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        tools_resp = self.request("tools/list", {}, timeout=30.0)
        if "error" in tools_resp:
            raise RuntimeError(f"tools/list failed: {tools_resp['error']}")
        tools = tools_resp["result"].get("tools", [])
        schemas = {
            t["name"]: t.get("inputSchema", {}).get("properties", {}) for t in tools
        }
        return resp["result"], schemas

    def call_tool(self, name, arguments, timeout=120.0):
        t0 = time.perf_counter()
        resp = self.request(
            "tools/call", {"name": name, "arguments": arguments}, timeout=timeout
        )
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        err = extract_tool_error(resp)
        return elapsed_ms, resp, err

    def _try_reap(self):
        try:
            pid, status, ru = os.wait4(self.pid, os.WNOHANG)
        except ChildProcessError:
            return True
        if pid == self.pid:
            self.max_rss_bytes = (
                ru.ru_maxrss if sys.platform == "darwin" else ru.ru_maxrss * 1024
            )
            self.proc.returncode = os.waitstatus_to_exitcode(status)
            return True
        return False

    def close(self):
        if self._closed:
            return
        self._closed = True
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
        except OSError:
            pass
        # Wait briefly for graceful exit, then terminate/kill ONLY our pid
        reaped = False
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline:
            if self._try_reap():
                reaped = True
                break
            time.sleep(0.05)
        if not reaped:
            try:
                self.proc.terminate()
            except OSError:
                pass
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline:
                if self._try_reap():
                    reaped = True
                    break
                time.sleep(0.05)
        if not reaped:
            try:
                self.proc.kill()
            except OSError:
                pass
            try:
                _, status, ru = os.wait4(self.pid, 0)
                self.max_rss_bytes = (
                    ru.ru_maxrss if sys.platform == "darwin" else ru.ru_maxrss * 1024
                )
                self.proc.returncode = os.waitstatus_to_exitcode(status)
            except ChildProcessError:
                self.proc.wait()


def extract_tool_text(resp):
    result = resp.get("result") or {}
    parts = []
    for block in result.get("content") or []:
        if isinstance(block, dict) and block.get("type") == "text":
            parts.append(block.get("text", ""))
    return "\n".join(parts)


def _clean_err(msg):
    return " ".join(str(msg).split())[:240]


def extract_tool_error(resp):
    if "error" in resp:
        return _clean_err(json.dumps(resp["error"]))
    result = resp.get("result") or {}
    text = extract_tool_text(resp)
    if result.get("isError"):
        return _clean_err(text or "isError=true")
    if text.startswith("# Error"):
        return _clean_err(text)
    try:
        parsed = json.loads(text)
    except (json.JSONDecodeError, TypeError):
        return None
    if isinstance(parsed, dict):
        if "error" in parsed and parsed["error"]:
            return _clean_err(parsed["error"])
        if parsed.get("status") == "error":
            return _clean_err(parsed.get("message") or parsed)
    return None


def parse_search_items(resp):
    """Return list of normalized candidate items: {item_id, name, path, kind}."""
    result = resp.get("result") or {}
    data = result.get("structuredContent")
    if data is None:
        text = extract_tool_text(resp)
        try:
            data = json.loads(text)
        except (json.JSONDecodeError, TypeError):
            return []
    if not isinstance(data, dict):
        return []
    raw_items = data.get("results") or data.get("items") or []
    out = []
    for item in raw_items:
        if not isinstance(item, dict):
            continue
        raw_id = item.get("item_id", item.get("id"))
        item_id = None
        if raw_id is not None:
            try:
                item_id = int(raw_id)
            except (ValueError, TypeError):
                item_id = None
        raw_path = item.get("path")
        if isinstance(raw_path, list):
            path_str = "::".join(str(p) for p in raw_path)
        else:
            path_str = str(raw_path) if raw_path else ""
        out.append(
            {
                "item_id": item_id,
                "name": str(item.get("name") or ""),
                "path": path_str,
                "kind": str(item.get("kind") or "").lower(),
            }
        )
    return out


def choose_target_item(candidates, query, prefer_path):
    """Pick the best matching item (preferring exact non-reexport definitions)."""
    q_low = query.lower()

    def rank(it):
        exact_path = 0 if it["path"] == prefer_path else 1
        exact_name = 0 if it["name"] == query else (1 if it["name"].lower() == q_low else 2)
        non_use = 0 if it["kind"] not in ("use", "import", "reexport") else 1
        good_kind = 0 if it["kind"] in ("struct", "trait", "enum", "function") else 1
        return (exact_name, non_use, good_kind, exact_path, len(it["path"]))

    if not candidates:
        return None
    return sorted(candidates, key=rank)[0]


def percentile(values, p):
    if not values:
        return None
    xs = sorted(values)
    if len(xs) == 1:
        return xs[0]
    k = p * (len(xs) - 1)
    lo = math.floor(k)
    hi = math.ceil(k)
    if lo == hi:
        return xs[lo]
    return xs[lo] + (xs[hi] - xs[lo]) * (k - lo)


def dir_size_bytes(path):
    total = 0
    for root, _, files in os.walk(path):
        for fn in files:
            fp = os.path.join(root, fn)
            try:
                total += os.lstat(fp).st_size
            except OSError:
                pass
    return total


def cache_breakdown_bytes(cache_dir):
    total = dir_size_bytes(cache_dir)
    source = docs_json = search_idx = deps_json = 0
    docs_items = None
    for root, dirs, files in os.walk(cache_dir):
        rel = os.path.relpath(root, cache_dir)
        parts = Path(rel).parts
        if "source" in parts:
            for fn in files:
                try:
                    source += os.lstat(os.path.join(root, fn)).st_size
                except OSError:
                    pass
            continue
        if "search_index" in parts:
            for fn in files:
                try:
                    search_idx += os.lstat(os.path.join(root, fn)).st_size
                except OSError:
                    pass
            continue
        for fn in files:
            fp = os.path.join(root, fn)
            try:
                sz = os.lstat(fp).st_size
            except OSError:
                continue
            if fn == "dependencies.json":
                deps_json += sz
            elif fn.endswith(".json") and "docs" in fn:
                docs_json += sz
                if docs_items is None:
                    try:
                        with open(fp, "r", encoding="utf-8") as f:
                            idx = json.load(f).get("index")
                        if isinstance(idx, dict):
                            docs_items = len(idx)
                    except (OSError, json.JSONDecodeError, AttributeError):
                        pass
    return {
        "total": total,
        "source": source,
        "docs_json": docs_json,
        "search_index": search_idx,
        "dependencies_json": deps_json,
        "docs_items": docs_items,
    }


def detect_surface(schemas):
    if "get_item" in schemas and "crate_overview" in schemas:
        return "v1"
    if "get_item_docs" in schemas and "structure" in schemas:
        return "legacy"
    raise RuntimeError(f"Cannot detect surface from tools: {sorted(schemas)}")


def get_loadavg():
    return tuple(round(x, 2) for x in os.getloadavg())


def fmt_ms(ms):
    if ms is None:
        return "-"
    if ms >= 1000.0:
        return f"{ms / 1000.0:.2f} s"
    return f"{ms:.1f} ms"


def fmt_mib(b):
    if not b:
        return "-"
    return f"{b / (1024 * 1024):.1f} MiB"


def run_crate(binary, spec, surface_arg, warm_runs, cache_dir, cold_timeout, warm_timeout):
    client = McpStdioClient(binary, cache_dir)
    sampler = RssSampler(client.pid)
    sampler.start()
    load_before = get_loadavg()
    results = {}
    detected_surface = surface_arg
    selected_item = None

    try:
        server_info, schemas = client.initialize()
        if surface_arg == "auto":
            detected_surface = detect_surface(schemas)

        ctx = {
            "crate": spec["crate"],
            "version": spec["version"],
            "query": spec["query"],
            "item_id": None,
            "item_path": spec["prefer_path"],
        }

        for scenario, is_warm in SCENARIOS:
            if scenario in ("get_docs", "get_source") and detected_surface == "legacy" and ctx["item_id"] is None:
                results[scenario] = {
                    "ok": 0,
                    "runs": warm_runs,
                    "p50_ms": None,
                    "p95_ms": None,
                    "peak_rss_bytes": sampler.peak_bytes(),
                    "error": "skipped: no item_id resolved from search",
                }
                continue

            tool_name, arguments = build_tool_call(detected_surface, scenario, ctx, schemas)
            runs = warm_runs if is_warm else 1
            timeout = warm_timeout if is_warm else cold_timeout
            sampler.reset_window()
            timings = []
            error = None
            first_resp = None

            for i in range(runs):
                try:
                    ms, resp, err = client.call_tool(tool_name, arguments, timeout=timeout)
                except Exception as exc:
                    error = str(exc)[:240]
                    break
                sampler.sample_now()
                if err:
                    error = err
                    if i == 0:
                        timings.append(ms)
                        break
                    break
                timings.append(ms)
                if first_resp is None:
                    first_resp = resp

            peak_rss = sampler.peak_bytes()
            ok_count = len(timings) if error is None else (len(timings) - 1 if timings else 0)
            results[scenario] = {
                "tool": tool_name,
                "ok": ok_count,
                "runs": runs,
                "p50_ms": percentile(timings, 0.50) if error is None else (timings[0] if timings else None),
                "p95_ms": percentile(timings, 0.95) if error is None else (timings[0] if timings else None),
                "peak_rss_bytes": peak_rss,
                "error": error,
            }

            if scenario == "first_use" and first_resp is not None:
                candidates = parse_search_items(first_resp)
                chosen = choose_target_item(candidates, spec["query"], spec["prefer_path"])
                if chosen:
                    selected_item = chosen
                    if chosen["item_id"] is not None:
                        ctx["item_id"] = chosen["item_id"]
                    if chosen["path"]:
                        ctx["item_path"] = chosen["path"]
    finally:
        sampler.stop()
        client.close()

    load_after = get_loadavg()
    disk = cache_breakdown_bytes(cache_dir)
    server_peak_rss = max(
        [r["peak_rss_bytes"] for r in results.values()] or [0]
    )

    return {
        "crate": spec["crate"],
        "version": spec["version"],
        "surface": detected_surface,
        "selected_item": selected_item,
        "load_before": load_before,
        "load_after": load_after,
        "server_peak_rss_bytes": server_peak_rss,
        "tree_maxrss_bytes": client.max_rss_bytes,
        "cache_bytes": disk,
        "scenarios": results,
    }


def print_markdown_report(crate_reports, binary, warm_runs):
    print(f"Binary: {binary}")
    print(f"Warm runs per scenario: {warm_runs}")
    print()
    print(
        "| Crate | Scenario | Tool | Runs | p50 | p95 | Peak RSS | Status |"
    )
    print("|---|---|---|---:|---:|---:|---:|---|")
    for rep in crate_reports:
        crate_label = f"{rep['crate']} {rep['version']}"
        for scenario, _ in SCENARIOS:
            r = rep["scenarios"].get(scenario)
            if not r:
                continue
            status = "ok" if r["error"] is None else f"FAIL: {r['error']}"
            print(
                f"| {crate_label} | {scenario} | `{r.get('tool', '-')}` | "
                f"{r['ok']}/{r['runs']} | {fmt_ms(r['p50_ms'])} | {fmt_ms(r['p95_ms'])} | "
                f"{fmt_mib(r['peak_rss_bytes'])} | {status} |"
            )

    print()
    print("| Crate | Items | Cache Total | source/ | docs.json | search_index/ | deps.json | Server Peak RSS | Tree Peak RSS (wait4) | Load (before -> after) |")
    print("|---|---:|---:|---:|---:|---:|---:|---:|---:|---|")
    for rep in crate_reports:
        d = rep["cache_bytes"]
        items = str(d["docs_items"]) if d.get("docs_items") is not None else "-"
        lb = " ".join(f"{x:.2f}" for x in rep["load_before"])
        la = " ".join(f"{x:.2f}" for x in rep["load_after"])
        print(
            f"| {rep['crate']} {rep['version']} | {items} | {fmt_mib(d['total'])} | "
            f"{fmt_mib(d['source'])} | {fmt_mib(d['docs_json'])} | "
            f"{fmt_mib(d['search_index'])} | {fmt_mib(d['dependencies_json'])} | "
            f"{fmt_mib(rep['server_peak_rss_bytes'])} | {fmt_mib(rep['tree_maxrss_bytes'])} | `{lb}` -> `{la}` |"
        )


def main():
    parser = argparse.ArgumentParser(description="Benchmark rust-docs-mcp over stdio JSON-RPC.")
    parser.add_argument(
        "--binary",
        default="./target/release/rust-docs-mcp",
        help="Path to rust-docs-mcp binary (default: ./target/release/rust-docs-mcp)",
    )
    parser.add_argument(
        "--surface",
        choices=("auto", "legacy", "v1"),
        default="auto",
        help="Tool surface mapping (default: auto-detect via tools/list)",
    )
    parser.add_argument(
        "--warm-runs",
        type=int,
        default=20,
        help="Iterations per warm scenario (default: 20)",
    )
    parser.add_argument(
        "--crates",
        default="serde,tokio,clap,rmcp",
        help="Comma-separated crates to benchmark (default: serde,tokio,clap,rmcp)",
    )
    parser.add_argument(
        "--cache-root",
        default=None,
        help="Root directory for fresh per-crate cache dirs (default: temp dir)",
    )
    parser.add_argument(
        "--keep-cache",
        action="store_true",
        help="Keep cache directories after completion",
    )
    parser.add_argument(
        "--cold-timeout",
        type=float,
        default=900.0,
        help="Timeout in seconds for cold first_use calls (default: 900)",
    )
    parser.add_argument(
        "--warm-timeout",
        type=float,
        default=180.0,
        help="Timeout in seconds for warm calls (default: 180)",
    )
    parser.add_argument(
        "--json-out",
        default=None,
        help="Write raw JSON results to this file",
    )
    args = parser.parse_args()

    binary = os.path.abspath(args.binary)
    if not os.path.isfile(binary):
        sys.exit(f"Binary not found: {binary}")

    crate_names = [c.strip() for c in args.crates.split(",") if c.strip()]
    for name in crate_names:
        if name not in CRATES:
            sys.exit(f"Unknown crate '{name}'. Choose from: {', '.join(CRATES)}")

    created_root = False
    if args.cache_root:
        cache_root = Path(args.cache_root).resolve()
        cache_root.mkdir(parents=True, exist_ok=True)
    else:
        cache_root = Path(tempfile.mkdtemp(prefix="rdm-bench-"))
        created_root = True

    reports = []
    try:
        for name in crate_names:
            spec = CRATES[name]
            crate_cache = cache_root / f"{spec['crate']}-{spec['version']}"
            if crate_cache.exists():
                shutil.rmtree(crate_cache)
            crate_cache.mkdir(parents=True, exist_ok=True)
            print(
                f"==> Benchmarking {spec['crate']} {spec['version']} (load: {get_loadavg()})...",
                file=sys.stderr,
                flush=True,
            )
            rep = run_crate(
                binary=binary,
                spec=spec,
                surface_arg=args.surface,
                warm_runs=args.warm_runs,
                cache_dir=crate_cache,
                cold_timeout=args.cold_timeout,
                warm_timeout=args.warm_timeout,
            )
            reports.append(rep)
    finally:
        if created_root and not args.keep_cache:
            shutil.rmtree(cache_root, ignore_errors=True)

    print_markdown_report(reports, binary, args.warm_runs)

    if args.json_out:
        out_path = Path(args.json_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        with open(out_path, "w", encoding="utf-8") as f:
            json.dump(
                {
                    "binary": binary,
                    "warm_runs": args.warm_runs,
                    "crates": reports,
                },
                f,
                indent=2,
            )


if __name__ == "__main__":
    main()
