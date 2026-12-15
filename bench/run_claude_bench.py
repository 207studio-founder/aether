#!/usr/bin/env python3
import argparse
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_polyglot_bench as rpb

RESULTS_DIR = Path(__file__).resolve().parent / "results"
DEFAULT_AETHER_BIN = Path(__file__).resolve().parent.parent / "target" / "release" / "aether"


def sanitize_log(text: str) -> str:
    home = str(Path.home())
    if home:
        text = text.replace(home, "<home>")
    return text


def run_claude_task(
    task: dict,
    engine: str,
    model: str,
    effort: str,
    repo_rev: str,
    aether_bin: Path,
) -> dict:
    tid = task["id"]
    mslug = rpb.model_slug(model)
    ws = rpb.BENCH_TMP_ROOT / f"claude-{engine}-{mslug}" / tid
    rpb.prepare_workspace(task, ws)
    prompt = rpb.build_prompt(task, ws)

    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(ws / ".bench-target")
    env["MAC_BUILD_GATE"] = "off"
    env["BOLT"] = "off"

    if engine == "stock":
        cmd = [
            "/usr/bin/time",
            "-l",
            "claude",
            "-p",
            prompt,
            "--model",
            model,
            "--effort",
            effort,
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--no-chrome",
            "--no-session-persistence",
            "--permission-mode",
            "bypassPermissions",
            "--dangerously-skip-permissions",
            "--output-format",
            "json",
        ]
    elif engine == "aether":
        cmd = [
            "/usr/bin/time",
            "-l",
            str(aether_bin),
            "wrap-claude",
            prompt,
            "--model",
            model,
            "--effort",
            effort,
            "--workspace",
            str(ws),
            "--sandbox",
            "auto",
            "--json",
        ]
    elif engine == "native":
        api_model = "claude-sonnet-5-5" if model == "sonnet" else model
        safe_sid = re.sub(r"[^a-zA-Z0-9_-]+", "_", f"cnative_{mslug}_{tid}_{int(time.time())}")
        cmd = [
            "/usr/bin/time",
            "-l",
            str(aether_bin),
            "run",
            "--json",
            "--provider",
            "anthropic",
            "--model",
            api_model,
            "--workspace",
            str(ws),
            "--session",
            safe_sid,
            "--sandbox",
            "auto",
            "--max-turns",
            "30",
            prompt,
        ]
    else:
        raise ValueError(f"unsupported engine: {engine}")

    t0 = time.monotonic()
    try:
        proc = subprocess.run(cmd, cwd=ws, env=env, capture_output=True, text=True, timeout=600)
        wall_s = time.monotonic() - t0
        proc_returncode = proc.returncode
        stdout = proc.stdout
        stderr = proc.stderr
    except subprocess.TimeoutExpired as exc:
        wall_s = time.monotonic() - t0
        proc_returncode = 124
        stdout = exc.stdout.decode() if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        stderr = exc.stderr.decode() if isinstance(exc.stderr, bytes) else (exc.stderr or "")

    rss_bytes = rpb.parse_time_l_rss_bytes(stderr)
    parsed = {}
    for line in stdout.splitlines():
        s = line.strip()
        if s.startswith("{"):
            try:
                parsed = json.loads(s)
            except Exception:
                pass
    if not parsed and stdout.strip().startswith("{"):
        try:
            parsed = json.loads(stdout)
        except Exception:
            pass

    usage = parsed.get("usage") or {}
    if engine == "native":
        in_tok = int(usage.get("input_tokens") or 0)
        cache_create = int(usage.get("cache_write_tokens") or 0)
        cache_read = int(usage.get("cache_read_tokens") or 0)
        out_tok = int(usage.get("output_tokens") or 0)
        uncached = in_tok + cache_create
        total_in = uncached + cache_read
        turns = int(parsed.get("turns") or 0)
        cost_usd = float(parsed.get("cost_usd") or 0.0)
        resolved_model = "claude-sonnet-5-5" if model == "sonnet" else model
        tools_mode = "aether_native_rust_3tool"
        engine_label = "claude-aether-native"
    else:
        in_tok = int(usage.get("input_tokens") or 0)
        cache_create = int(usage.get("cache_creation_input_tokens") or 0)
        cache_read = int(usage.get("cache_read_input_tokens") or 0)
        out_tok = int(usage.get("output_tokens") or 0)
        uncached = in_tok + cache_create
        total_in = uncached + cache_read
        turns = int(parsed.get("num_turns") or 0)
        cost_usd = float(parsed.get("total_cost_usd") or 0.0)
        resolved_model = model
        tools_mode = "aether_3tool_mcp" if engine == "aether" else "claude_builtin_default"
        engine_label = f"claude-{engine}"

    passed, verify_log = rpb.grade_workspace(task, ws)
    verify_path = rpb.BENCH_TMP_ROOT / f"claude-{engine}-{mslug}-{tid}-verify.log"
    verify_path.write_text(verify_log)
    added, deleted = rpb.count_diff_lines(ws)

    return {
        "task_id": tid,
        "lang": task["lang"],
        "slug": task["slug"],
        "engine": engine_label,
        "model": resolved_model,
        "reasoning_effort": effort if engine != "native" else "default",
        "benchmark_commit": repo_rev,
        "fairness_controls": {
            "setting_sources": "empty" if engine != "native" else "n/a (direct Rust binary)",
            "strict_mcp_config": engine != "native",
            "no_chrome": True,
            "no_session_persistence": True,
            "tools_mode": tools_mode,
            "meta_deleted_before_run": True,
            "tests_restored_before_grade": True,
        },
        "exit_code": proc_returncode,
        "passed": passed,
        "wall_s": round(wall_s, 2),
        "peak_rss_mb": round(rss_bytes / (1024 * 1024), 2),
        "turns": turns,
        "total_input_tokens": total_in,
        "uncached_input_tokens": uncached,
        "cache_creation_input_tokens": cache_create,
        "cached_tokens": cache_read,
        "output_tokens": out_tok,
        "cost_usd": round(cost_usd, 6),
        "diff_added": added,
        "diff_deleted": deleted,
        "verify_tail": sanitize_log(verify_log[-800:]) if not passed else "",
    }


def summarize(rows: list[dict]) -> dict:
    return {
        "passed": sum(1 for r in rows if r["passed"]),
        "total": len(rows),
        "wall_s": round(sum(r["wall_s"] for r in rows), 2),
        "avg_rss_mb": round(sum(r["peak_rss_mb"] for r in rows) / max(1, len(rows)), 2),
        "total_in": sum(r["total_input_tokens"] for r in rows),
        "uncached_in": sum(r["uncached_input_tokens"] for r in rows),
        "cache_create": sum(r.get("cache_creation_input_tokens", 0) for r in rows),
        "cached": sum(r["cached_tokens"] for r in rows),
        "output": sum(r["output_tokens"] for r in rows),
        "cost_usd": round(sum(r["cost_usd"] for r in rows), 4),
    }


def result_filename(mslug: str, eng: str) -> str:
    if eng == "native":
        return f"polyglot-claude-{mslug}-aether-native.json"
    return f"polyglot-claude-{mslug}-{eng}.json"


def print_summary(tasks: list[dict], model: str) -> None:
    mslug = rpb.model_slug(model)
    stock_p = RESULTS_DIR / result_filename(mslug, "stock")
    aether_p = RESULTS_DIR / result_filename(mslug, "aether")
    native_p = RESULTS_DIR / result_filename(mslug, "native")
    stock = {r["task_id"]: r for r in json.loads(stock_p.read_text())} if stock_p.exists() else {}
    aether = {r["task_id"]: r for r in json.loads(aether_p.read_text())} if aether_p.exists() else {}
    native = {r["task_id"]: r for r in json.loads(native_p.read_text())} if native_p.exists() else {}
    print(f"\n=== CLAUDE POLYGLOT 3-WAY ({model} / claude-sonnet-5-5) ===")
    print("| Task | Engine | Pass | Wall (s) | RSS (MB) | Turns | Total In | Uncached In | Output | Cost ($) |")
    print("| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for t in tasks:
        tid = t["id"]
        for eng, store in [("stock", stock), ("aether-wrap", aether), ("aether-native", native)]:
            d = store.get(tid)
            if not d:
                continue
            print(
                f"| {tid} | {eng} | {d['passed']} | {d['wall_s']} | {d['peak_rss_mb']} | "
                f"{d['turns']} | {d['total_input_tokens']} | {d['uncached_input_tokens']} | "
                f"{d['output_tokens']} | {d['cost_usd']:.4f} |"
            )
    for eng, store in [("stock", stock), ("aether-wrap", aether), ("aether-native", native)]:
        rows = [store[t["id"]] for t in tasks if t["id"] in store]
        if rows:
            s = summarize(rows)
            print(
                f"SUMMARY [{model} / {eng}]: pass={s['passed']}/{s['total']} "
                f"wall={s['wall_s']}s avg_rss={s['avg_rss_mb']}MB total_in={s['total_in']} "
                f"uncached_in={s['uncached_in']} cache_create={s['cache_create']} "
                f"cached={s['cached']} out={s['output']} cost=${s['cost_usd']:.4f}"
            )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--engine", choices=["stock", "aether", "native", "both", "all"], default="both")
    parser.add_argument("--model", default="sonnet")
    parser.add_argument("--effort", default="medium")
    parser.add_argument("--resume", action="store_true")
    parser.add_argument("--only", default=None)
    parser.add_argument("--aether-bin", default=str(DEFAULT_AETHER_BIN))
    parser.add_argument("--compare", action="store_true")
    args = parser.parse_args()

    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    rpb.BENCH_TMP_ROOT.mkdir(parents=True, exist_ok=True)
    repo_rev = rpb.ensure_polyglot_source()
    tasks = [t for t in rpb.TASKS if not args.only or t["id"] == args.only]
    if not tasks:
        raise ValueError(f"no matching task for --only={args.only}")

    if args.compare:
        print_summary(tasks, args.model)
        return 0

    if args.engine == "both":
        engines = ["stock", "aether"]
    elif args.engine == "all":
        engines = ["stock", "aether", "native"]
    else:
        engines = [args.engine]
    mslug = rpb.model_slug(args.model)
    aether_bin = Path(args.aether_bin)

    for eng in engines:
        out_file = RESULTS_DIR / result_filename(mslug, eng)
        existing = (
            {r["task_id"]: r for r in json.loads(out_file.read_text())}
            if out_file.exists() and (args.only or args.resume)
            else {}
        )
        for t in tasks:
            if args.resume and t["id"] in existing:
                print(f"Skipping claude-{eng} ({args.model}) on {t['id']}", flush=True)
                continue
            print(f"Running claude-{eng} ({args.model}, effort={args.effort}) on {t['id']}...", flush=True)
            res = run_claude_task(t, eng, args.model, args.effort, repo_rev, aether_bin)
            print(json.dumps(res), flush=True)
            existing[t["id"]] = res
            ordered = [existing[x["id"]] for x in rpb.TASKS if x["id"] in existing]
            out_file.write_text(json.dumps(ordered, indent=2))
        print(f"Wrote {out_file}", flush=True)

    print_summary(rpb.TASKS if not args.only else tasks, args.model)
    return 0


if __name__ == "__main__":
    sys.exit(main())
