#!/usr/bin/env python3
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

POLYGLOT_REPO_URL = "https://github.com/Aider-AI/polyglot-benchmark"
POLYGLOT_SRC = Path(os.environ.get("AETHER_POLYGLOT_SRC", "/tmp/aether-polyglot-src"))
BENCH_TMP_ROOT = Path(os.environ.get("AETHER_POLYGLOT_WORK", "/tmp/aether-polyglot-bench"))
RESULTS_DIR = Path(__file__).resolve().parent
DEFAULT_AETHER_BIN = RESULTS_DIR.parent / "target" / "release" / "aether"
AETHER_BIN = Path(os.environ.get("AETHER_BIN", str(DEFAULT_AETHER_BIN)))

CODEX_DISABLED_MCPS = [
    "node_repl",
    "mobile-mcp",
    "reasonmachines",
    "ttoryeot",
]

TASKS = [
    {"id": "rust_forth", "lang": "rust", "slug": "forth"},
    {"id": "rust_doubly_linked_list", "lang": "rust", "slug": "doubly-linked-list"},
    {"id": "rust_parallel_letter_frequency", "lang": "rust", "slug": "parallel-letter-frequency"},
    {"id": "rust_react", "lang": "rust", "slug": "react"},
    {"id": "go_paasio", "lang": "go", "slug": "paasio"},
    {"id": "go_tree_building", "lang": "go", "slug": "tree-building"},
    {"id": "go_react", "lang": "go", "slug": "react"},
    {"id": "go_forth", "lang": "go", "slug": "forth"},
    {"id": "python_sgf_parsing", "lang": "python", "slug": "sgf-parsing"},
    {"id": "python_rest_api", "lang": "python", "slug": "rest-api"},
    {"id": "python_zebra_puzzle", "lang": "python", "slug": "zebra-puzzle"},
    {"id": "python_react", "lang": "python", "slug": "react"},
]


def ensure_polyglot_source() -> str:
    if not (POLYGLOT_SRC / ".git").exists():
        POLYGLOT_SRC.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            ["git", "clone", "--depth", "1", POLYGLOT_REPO_URL, str(POLYGLOT_SRC)],
            check=True,
        )
    return subprocess.check_output(
        ["git", "-C", str(POLYGLOT_SRC), "rev-parse", "HEAD"], text=True
    ).strip()


def exercise_src_dir(task: dict) -> Path:
    return POLYGLOT_SRC / task["lang"] / "exercises" / "practice" / task["slug"]


def load_meta_config(src_dir: Path) -> dict:
    cfg_path = src_dir / ".meta" / "config.json"
    if cfg_path.exists():
        return json.loads(cfg_path.read_text())
    return {}


def prepare_workspace(task: dict, dest: Path) -> None:
    src = exercise_src_dir(task)
    if not src.exists():
        raise FileNotFoundError(f"missing exercise directory: {src}")
    if dest.exists():
        shutil.rmtree(dest)
    shutil.copytree(src, dest)
    meta_dir = dest / ".meta"
    if meta_dir.exists():
        shutil.rmtree(meta_dir)
    subprocess.run(["git", "init", "-q"], cwd=dest, check=True)
    subprocess.run(["git", "config", "user.name", "bench"], cwd=dest, check=True)
    subprocess.run(["git", "config", "user.email", "bench@example.test"], cwd=dest, check=True)
    subprocess.run(["git", "add", "."], cwd=dest, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=dest, check=True)


def restore_official_tests(task: dict, ws: Path) -> None:
    src = exercise_src_dir(task)
    cfg = load_meta_config(src)
    files = cfg.get("files") or {}
    for rel in list(files.get("test") or []) + list(files.get("invalidator") or []):
        src_file = src / rel
        if src_file.exists():
            dst_file = ws / rel
            dst_file.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src_file, dst_file)


def test_command_for_lang(lang: str) -> tuple[list[str], str]:
    if lang == "rust":
        return (["cargo", "test", "--", "--include-ignored"], "cargo test -- --include-ignored")
    if lang == "go":
        return (["go", "test", "./..."], "go test ./...")
    if lang == "python":
        return (
            ["python3", "-m", "unittest", "discover", "-s", ".", "-p", "*_test.py"],
            'python3 -m unittest discover -s . -p "*_test.py"',
        )
    raise ValueError(f"unsupported lang: {lang}")


def build_prompt(task: dict, ws: Path) -> str:
    lang = task["lang"]
    _, verify_cmd = test_command_for_lang(lang)
    src = exercise_src_dir(task)
    cfg = load_meta_config(src)
    sol_files = ", ".join((cfg.get("files") or {}).get("solution") or []) or "starter source file(s)"

    docs_parts = []
    for rel in [".docs/instructions.md", ".docs/instructions.append.md"]:
        p = ws / rel
        if p.exists():
            docs_parts.append(p.read_text().strip())
    instructions = "\n\n".join(docs_parts)

    return (
        f"Implement the `{task['slug']}` exercise in {lang.upper()} so that all tests pass.\n"
        f"- Target solution file(s): {sol_files}\n"
        f"- Do not modify the test files.\n"
        f"- Verify your implementation by running `{verify_cmd}` cleanly until all tests pass.\n\n"
        f"Exercise instructions:\n{instructions}"
    )


def grade_workspace(task: dict, ws: Path) -> tuple[bool, str]:
    restore_official_tests(task, ws)
    cmd, _ = test_command_for_lang(task["lang"])
    env = os.environ.copy()
    if task["lang"] == "rust":
        env["CARGO_TARGET_DIR"] = str(ws / ".bench-target")
        env["MAC_BUILD_GATE"] = "off"
        env["BOLT"] = "off"
        env["RUSTC_WRAPPER"] = ""
        env["CARGO_BUILD_RUSTC_WRAPPER"] = ""
        env["CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"] = ""
        real_cargo = shutil.which("cargo")
        try:
            real_cargo = subprocess.check_output(["rustup", "which", "cargo"], text=True).strip()
            real_rustc = subprocess.check_output(["rustup", "which", "rustc"], text=True).strip()
            env["RUSTC"] = real_rustc
            cmd = [real_cargo, *cmd[1:]]
        except Exception:
            pass
    try:
        p = subprocess.run(cmd, cwd=ws, env=env, capture_output=True, text=True, timeout=60)
        ok = p.returncode == 0
        log = p.stdout + "\n" + p.stderr
        return ok, log
    except subprocess.TimeoutExpired as exc:
        out = exc.stdout.decode() if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        err = exc.stderr.decode() if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        return False, f"GRADE_TIMEOUT after 60s\n{out}\n{err}"


def parse_time_l_rss_bytes(stderr_text: str) -> int:
    m = re.search(r"(\d+)\s+maximum resident set size", stderr_text)
    return int(m.group(1)) if m else 0


def count_diff_lines(ws: Path) -> tuple[int, int]:
    p = subprocess.run(
        ["git", "diff", "--numstat"],
        cwd=ws,
        capture_output=True,
        text=True,
    )
    added = 0
    deleted = 0
    for line in p.stdout.splitlines():
        parts = line.split("\t")
        if len(parts) >= 2 and parts[0].isdigit() and parts[1].isdigit():
            added += int(parts[0])
            deleted += int(parts[1])
    return added, deleted


def verify_ground_truth(tasks: list[dict], repo_rev: str) -> int:
    print(f"=== Polyglot Ground-Truth Verification (rev={repo_rev[:12]}) ===")
    all_ok = True
    for t in tasks:
        tid = t["id"]
        pre_ws = BENCH_TMP_ROOT / "gt" / f"{tid}_pre"
        prepare_workspace(t, pre_ws)
        pre_ok, pre_log = grade_workspace(t, pre_ws)
        src = exercise_src_dir(t)
        cfg = load_meta_config(src)
        ex_files = (cfg.get("files") or {}).get("example") or []
        sol_files = (cfg.get("files") or {}).get("solution") or []

        post_ok = None
        post_log = ""
        if ex_files and sol_files:
            post_ws = BENCH_TMP_ROOT / "gt" / f"{tid}_post"
            prepare_workspace(t, post_ws)
            ex_src = src / ex_files[0]
            sol_dst = post_ws / sol_files[0]
            if ex_src.exists() and sol_dst.exists():
                shutil.copy2(ex_src, sol_dst)
                post_ok, post_log = grade_workspace(t, post_ws)

        print(f"[{tid}] pre_pass={pre_ok} (want False) | example_pass={post_ok} (want True)")
        if pre_ok or post_ok is not True:
            all_ok = False
            print("--- PRE LOG ---")
            print(pre_log[-1000:])
            print("--- POST LOG ---")
            print(post_log[-1000:])
    return 0 if all_ok else 1


def model_slug(model: str) -> str:
    return re.sub(r"[^a-zA-Z0-9._-]+", "_", model)


def run_codex_task(task: dict, model: str, effort: str, repo_rev: str) -> dict:
    tid = task["id"]
    mslug = model_slug(model)
    ws = BENCH_TMP_ROOT / f"codex-{mslug}" / tid
    prepare_workspace(task, ws)
    prompt = build_prompt(task, ws)

    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(ws / ".bench-target")

    cmd = [
        "/usr/bin/time",
        "-l",
        "codex",
        "exec",
        "--json",
        "-c",
        'approval_policy="never"',
        "-c",
        f'model_reasoning_effort="{effort}"',
        "-c",
        "features.memories=false",
    ]
    for mcp_name in CODEX_DISABLED_MCPS:
        cmd.extend(["-c", f"mcp_servers.{mcp_name}.enabled=false"])
    cmd.extend([
        "-s",
        "workspace-write",
        "--ephemeral",
        "-C",
        str(ws),
        "-m",
        model,
        prompt,
    ])

    t0 = time.monotonic()
    try:
        proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=600)
        wall_s = time.monotonic() - t0
        proc_returncode = proc.returncode
        proc_stdout = proc.stdout
        proc_stderr = proc.stderr
    except subprocess.TimeoutExpired as exc:
        wall_s = 600.0
        proc_returncode = 124
        proc_stdout = exc.stdout.decode() if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        proc_stderr = exc.stderr.decode() if isinstance(exc.stderr, bytes) else (exc.stderr or "")
    rss_bytes = parse_time_l_rss_bytes(proc_stderr)

    input_tokens = 0
    cached_tokens = 0
    output_tokens = 0
    turns = 0
    for line in proc_stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        if ev.get("type") == "turn.completed":
            turns += 1
            u = ev.get("usage") or {}
            input_tokens += int(u.get("input_tokens", 0))
            cached_tokens += int(u.get("cached_input_tokens", 0))
            output_tokens += int(u.get("output_tokens", 0))

    added, deleted = count_diff_lines(ws)
    passed, verify_log = grade_workspace(task, ws)
    if not passed:
        (BENCH_TMP_ROOT / f"codex-{mslug}-{tid}-verify.log").write_text(verify_log)

    uncached_tokens = max(0, input_tokens - cached_tokens)
    return {
        "task_id": tid,
        "lang": task["lang"],
        "slug": task["slug"],
        "repo_rev": repo_rev,
        "engine": "codex",
        "model": model,
        "fairness_config": {
            "reasoning_effort": effort,
            "memories": False,
            "disabled_personal_mcps": CODEX_DISABLED_MCPS,
            "meta_removed": True,
            "tests_restored_before_grade": True,
        },
        "exit_code": proc_returncode,
        "passed": passed,
        "wall_s": round(wall_s, 2),
        "peak_rss_mb": round(rss_bytes / (1024 * 1024), 2),
        "turns": turns,
        "total_input_tokens": input_tokens,
        "uncached_input_tokens": uncached_tokens,
        "cached_tokens": cached_tokens,
        "output_tokens": output_tokens,
        "diff_added": added,
        "diff_deleted": deleted,
    }


def run_aether_task(
    task: dict,
    provider: str,
    model: str,
    effort: str,
    repo_rev: str,
    service_tier: str | None = None,
) -> dict:
    tid = task["id"]
    mslug = model_slug(model)
    ws = BENCH_TMP_ROOT / f"aether-{mslug}" / tid
    prepare_workspace(task, ws)
    prompt = build_prompt(task, ws)

    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(ws / ".bench-target")

    safe_sid = re.sub(r"[^a-zA-Z0-9_-]+", "_", f"poly_{mslug}_{tid}_{int(time.time())}")
    cmd = [
        "/usr/bin/time",
        "-l",
        str(AETHER_BIN),
        "run",
        "--json",
        "--provider",
        provider,
        "--model",
        model,
        "--reasoning-effort",
        effort,
    ]
    if service_tier:
        cmd.extend(["--service-tier", service_tier])
    cmd.extend([
        "--workspace",
        str(ws),
        "--session",
        safe_sid,
        "--max-turns",
        "30",
        prompt,
    ])

    t0 = time.monotonic()
    try:
        proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=600)
        wall_s = time.monotonic() - t0
        proc_returncode = proc.returncode
        proc_stdout = proc.stdout
        proc_stderr = proc.stderr
    except subprocess.TimeoutExpired as exc:
        wall_s = 600.0
        proc_returncode = 124
        proc_stdout = exc.stdout.decode() if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        proc_stderr = exc.stderr.decode() if isinstance(exc.stderr, bytes) else (exc.stderr or "")
    time_rss_bytes = parse_time_l_rss_bytes(proc_stderr)

    summary = {}
    for line in reversed(proc_stdout.splitlines()):
        line = line.strip()
        if line.startswith("{"):
            try:
                summary = json.loads(line)
                break
            except json.JSONDecodeError:
                pass

    usage = summary.get("usage") or {}
    rss_bytes = max(time_rss_bytes, int(summary.get("max_rss_bytes", 0)))
    added, deleted = count_diff_lines(ws)
    passed, verify_log = grade_workspace(task, ws)
    if not passed:
        (BENCH_TMP_ROOT / f"aether-{mslug}-{tid}-verify.log").write_text(verify_log)

    uncached = int(usage.get("input_tokens", 0))
    cached = int(usage.get("cache_read_tokens", 0))
    return {
        "task_id": tid,
        "lang": task["lang"],
        "slug": task["slug"],
        "repo_rev": repo_rev,
        "engine": "aether",
        "model": model,
        "fairness_config": {
            "reasoning_effort": effort,
            "service_tier": service_tier or "default",
            "meta_removed": True,
            "tests_restored_before_grade": True,
        },
        "exit_code": proc_returncode,
        "passed": passed,
        "wall_s": round(wall_s, 2),
        "peak_rss_mb": round(rss_bytes / (1024 * 1024), 2),
        "turns": int(summary.get("turns", 0)),
        "total_input_tokens": uncached + cached,
        "uncached_input_tokens": uncached,
        "cached_tokens": cached,
        "output_tokens": int(usage.get("output_tokens", 0)),
        "cost_usd": round(float(summary.get("cost_usd", 0.0)), 6),
        "diff_added": added,
        "diff_deleted": deleted,
    }


def result_path_for(model: str, engine: str) -> Path:
    return RESULTS_DIR / f"results-polyglot-{model_slug(model)}-{engine}.json"


def summarize_rows(rows: list[dict]) -> dict:
    return {
        "passed": sum(1 for r in rows if r["passed"]),
        "total": len(rows),
        "wall_s": round(sum(r["wall_s"] for r in rows), 2),
        "avg_rss_mb": round(sum(r["peak_rss_mb"] for r in rows) / max(1, len(rows)), 2),
        "total_in": sum(r["total_input_tokens"] for r in rows),
        "uncached_in": sum(r["uncached_input_tokens"] for r in rows),
        "cached": sum(r["cached_tokens"] for r in rows),
        "output": sum(r["output_tokens"] for r in rows),
    }


def print_compare(tasks: list[dict], models: list[str]) -> None:
    combined = {"codex": [], "aether": []}
    for model in models:
        codex_path = result_path_for(model, "codex")
        aether_path = result_path_for(model, "aether")
        codex = {r["task_id"]: r for r in json.loads(codex_path.read_text())} if codex_path.exists() else {}
        aether = {r["task_id"]: r for r in json.loads(aether_path.read_text())} if aether_path.exists() else {}
        if not codex and not aether:
            continue

        print(f"\n=== MODEL: {model} ===")
        print("| Task | Engine | Pass | Wall (s) | Peak RSS (MB) | Turns | Total In | Uncached In | Output | Diff |")
        print("| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |")
        for t in tasks:
            tid = t["id"]
            for eng, store in [("codex", codex), ("aether", aether)]:
                data = store.get(tid)
                if not data:
                    continue
                combined[eng].append(data)
                print(
                    f"| {tid} | {eng} | {data['passed']} | {data['wall_s']} | {data['peak_rss_mb']} | "
                    f"{data['turns']} | {data['total_input_tokens']} | {data['uncached_input_tokens']} | "
                    f"{data['output_tokens']} | +{data['diff_added']}/-{data['diff_deleted']} |"
                )

        for eng, store in [("codex", codex), ("aether", aether)]:
            rows = [store[t["id"]] for t in tasks if t["id"] in store]
            if rows:
                s = summarize_rows(rows)
                print(
                    f"MODEL SUMMARY [{model} / {eng}]: pass={s['passed']}/{s['total']} wall={s['wall_s']}s "
                    f"avg_rss={s['avg_rss_mb']}MB total_in={s['total_in']} uncached_in={s['uncached_in']} output={s['output']}"
                )

    print("\n=== COMBINED ALL MODELS ===")
    for eng in ["codex", "aether"]:
        rows = combined[eng]
        if rows:
            s = summarize_rows(rows)
            print(
                f"COMBINED [{eng}]: pass={s['passed']}/{s['total']} wall={s['wall_s']}s "
                f"avg_rss={s['avg_rss_mb']}MB total_in={s['total_in']} uncached_in={s['uncached_in']} output={s['output']}"
            )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--verify-ground-truth", action="store_true")
    parser.add_argument("--engine", choices=["codex", "aether"])
    parser.add_argument("--provider", default="openai")
    parser.add_argument("--model", default=None)
    parser.add_argument("--models", default="gpt-6.1-terra,gpt-6.2-sol,gpt-6.3-astra")
    parser.add_argument("--reasoning-effort", default="medium")
    parser.add_argument("--service-tier", default=None)
    parser.add_argument("--compare", action="store_true")
    parser.add_argument("--resume", action="store_true")
    parser.add_argument("--only", default=None)
    args = parser.parse_args()

    BENCH_TMP_ROOT.mkdir(parents=True, exist_ok=True)
    repo_rev = ensure_polyglot_source()
    selected = [t for t in TASKS if not args.only or t["id"] == args.only]
    if not selected:
        raise ValueError(f"no matching task for --only={args.only}")

    models = [args.model] if args.model else [m.strip() for m in args.models.split(",") if m.strip()]

    if args.verify_ground_truth:
        return verify_ground_truth(selected, repo_rev)

    if args.engine == "codex":
        for model in models:
            out_file = result_path_for(model, "codex")
            existing = {r["task_id"]: r for r in json.loads(out_file.read_text())} if out_file.exists() and (args.only or args.resume) else {}
            for t in selected:
                if args.resume and t["id"] in existing:
                    print(f"Skipping codex ({model}) on {t['id']} (already recorded)", flush=True)
                    continue
                print(f"Running codex ({model}, effort={args.reasoning_effort}) on {t['id']}...", flush=True)
                res = run_codex_task(t, model, args.reasoning_effort, repo_rev)
                print(json.dumps(res), flush=True)
                existing[t["id"]] = res
                ordered = [existing[x["id"]] for x in TASKS if x["id"] in existing]
                out_file.write_text(json.dumps(ordered, indent=2))
            print(f"Wrote {out_file}", flush=True)
    elif args.engine == "aether":
        for model in models:
            out_file = result_path_for(model, "aether")
            existing = {r["task_id"]: r for r in json.loads(out_file.read_text())} if out_file.exists() and (args.only or args.resume) else {}
            for t in selected:
                if args.resume and t["id"] in existing:
                    print(f"Skipping aether ({model}) on {t['id']} (already recorded)", flush=True)
                    continue
                print(f"Running aether ({model}, effort={args.reasoning_effort}) on {t['id']}...", flush=True)
                res = run_aether_task(
                    t,
                    args.provider,
                    model,
                    args.reasoning_effort,
                    repo_rev,
                    args.service_tier,
                )
                print(json.dumps(res), flush=True)
                existing[t["id"]] = res
                ordered = [existing[x["id"]] for x in TASKS if x["id"] in existing]
                out_file.write_text(json.dumps(ordered, indent=2))
            print(f"Wrote {out_file}", flush=True)

    if args.compare or args.engine:
        print_compare(selected if args.only else TASKS, models)
    return 0


if __name__ == "__main__":
    sys.exit(main())
