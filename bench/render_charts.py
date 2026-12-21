#!/usr/bin/env python3
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RESULTS = ROOT / "bench" / "results"
ASSETS = ROOT / "assets"
DOCS_ASSETS = ROOT / "docs" / "assets"

MODELS = [
    ("gpt-6.1-terra", "GPT-6.1 Terra"),
    ("gpt-6.2-sol", "GPT-6.2 Sol"),
    ("gpt-6.3-astra", "GPT-6.3 Astra"),
]


def load_model_pair(slug: str) -> tuple[dict, dict]:
    c_path = RESULTS / f"polyglot-{slug}-codex.json"
    a_path = RESULTS / f"polyglot-{slug}-aether.json"
    c_rows = json.loads(c_path.read_text()) if c_path.exists() else []
    a_rows = json.loads(a_path.read_text()) if a_path.exists() else []

    def agg(rows: list[dict]) -> dict:
        n = max(1, len(rows))
        return {
            "pass": sum(1 for r in rows if r["passed"]),
            "total": len(rows),
            "wall": round(sum(r["wall_s"] for r in rows), 2),
            "rss": round(sum(r["peak_rss_mb"] for r in rows) / n, 1),
            "tin": sum(r["total_input_tokens"] for r in rows),
            "unc": sum(r["uncached_input_tokens"] for r in rows),
            "out": sum(r["output_tokens"] for r in rows),
        }

    return agg(c_rows), agg(a_rows)


def load_claude_trio() -> dict:
    out = {}
    for key in ["stock", "aether", "aether-native"]:
        p = RESULTS / f"polyglot-claude-sonnet-{key}.json"
        rows = json.loads(p.read_text()) if p.exists() else []
        n = max(1, len(rows))
        raw_in = sum(r["uncached_input_tokens"] - r["cache_creation_input_tokens"] for r in rows)
        cc = sum(r["cache_creation_input_tokens"] for r in rows)
        cr = sum(r["cached_tokens"] for r in rows)
        out_tok = sum(r["output_tokens"] for r in rows)
        std_cost = raw_in * 3e-6 + cc * 3.75e-6 + cr * 0.30e-6 + out_tok * 15e-6
        out[key] = {
            "pass": sum(1 for r in rows if r["passed"]),
            "total": len(rows),
            "wall": round(sum(r["wall_s"] for r in rows), 2),
            "rss": round(sum(r["peak_rss_mb"] for r in rows) / n, 1),
            "tin": raw_in + cc + cr,
            "unc": raw_in + cc,
            "raw_in": raw_in,
            "out": out_tok,
            "std_cost": round(std_cost, 4),
        }
    return out


def render_hero_banner(combined_c: dict, combined_a: dict) -> str:
    tok_ratio = combined_c["tin"] / max(1, combined_a["tin"])
    rss_ratio = combined_c["rss"] / max(0.1, combined_a["rss"])
    pass_a = f"{combined_a['pass']}/{combined_a['total']}"
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 340" width="1200" height="340" role="img" aria-label="AETHER Universal Rust Agent Harness">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#070B14"/>
      <stop offset="55%" stop-color="#0D1528"/>
      <stop offset="100%" stop-color="#111C35"/>
    </linearGradient>
    <linearGradient id="accent" x1="0" y1="0" x2="1" y2="0">
      <stop offset="0%" stop-color="#22D3EE"/>
      <stop offset="50%" stop-color="#38BDF8"/>
      <stop offset="100%" stop-color="#818CF8"/>
    </linearGradient>
  </defs>
  <rect width="1200" height="340" rx="20" fill="url(#bg)"/>
  <rect x="1.5" y="1.5" width="1197" height="337" rx="18.5" fill="none" stroke="#1E293B" stroke-width="2"/>
  <circle cx="1060" cy="68" r="140" fill="#22D3EE" opacity="0.06"/>
  <circle cx="150" cy="290" r="110" fill="#818CF8" opacity="0.07"/>

  <rect x="56" y="44" width="232" height="28" rx="14" fill="#0F1E36" stroke="#22D3EE" stroke-opacity="0.4"/>
  <text x="172" y="62" text-anchor="middle" fill="#67E8F9" font-family="ui-monospace,SFMono-Regular,Menlo,monospace" font-size="12" font-weight="700">RUST NATIVE · MIT · v0.1.0</text>

  <text x="56" y="132" fill="url(#accent)" font-family="system-ui,-apple-system,Segoe UI,Roboto,sans-serif" font-size="68" font-weight="900" letter-spacing="2">AETHER</text>
  <text x="56" y="172" fill="#E2E8F0" font-family="system-ui,-apple-system,Segoe UI,Roboto,sans-serif" font-size="22" font-weight="500">Tiny, Hardened OAuth &amp; BYOK Universal Coding Agent Harness</text>
  <text x="56" y="204" fill="#94A3B8" font-family="system-ui,-apple-system,Segoe UI,Roboto,sans-serif" font-size="15">4.8 MB Rust · Official OAuth PKCE &amp; CLI Wrapper · macOS Seatbelt · Skydive Delta Video · 98.8% KV Cache</text>

  <g transform="translate(56,238)">
    <rect x="0" y="0" width="172" height="68" rx="12" fill="#0B1324" stroke="#1E293B"/>
    <text x="16" y="26" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">POLYGLOT PASS</text>
    <text x="16" y="53" fill="#34D399" font-family="ui-monospace,monospace" font-size="24" font-weight="800">{pass_a}</text>

    <rect x="188" y="0" width="182" height="68" rx="12" fill="#0B1324" stroke="#1E293B"/>
    <text x="204" y="26" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">INPUT TOKENS</text>
    <text x="204" y="53" fill="#22D3EE" font-family="ui-monospace,monospace" font-size="24" font-weight="800">{tok_ratio:.2f}x fewer</text>

    <rect x="386" y="0" width="178" height="68" rx="12" fill="#0B1324" stroke="#1E293B"/>
    <text x="402" y="26" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">AVG PEAK RSS</text>
    <text x="402" y="53" fill="#38BDF8" font-family="ui-monospace,monospace" font-size="24" font-weight="800">{rss_ratio:.2f}x lower</text>

    <rect x="580" y="0" width="166" height="68" rx="12" fill="#0B1324" stroke="#1E293B"/>
    <text x="596" y="26" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">TURN-0 PROMPT</text>
    <text x="596" y="53" fill="#A78BFA" font-family="ui-monospace,monospace" font-size="24" font-weight="800">538 tok</text>

    <rect x="762" y="0" width="160" height="68" rx="12" fill="#0B1324" stroke="#1E293B"/>
    <text x="778" y="26" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">COLD START</text>
    <text x="778" y="53" fill="#FBBF24" font-family="ui-monospace,monospace" font-size="24" font-weight="800">2.10 ms</text>

    <rect x="938" y="0" width="150" height="68" rx="12" fill="#0B1324" stroke="#1E293B"/>
    <text x="954" y="26" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">BINARY SIZE</text>
    <text x="954" y="53" fill="#F472B6" font-family="ui-monospace,monospace" font-size="24" font-weight="800">4.8 MB</text>
  </g>
</svg>
'''


def render_polyglot_chart(pairs: list[tuple[str, dict, dict]], combined_c: dict, combined_a: dict) -> str:
    max_tin = max(max(c["tin"], a["tin"]) for _, c, a in pairs)
    max_rss = max(max(c["rss"], a["rss"]) for _, c, a in pairs)
    max_wall = max(max(c["wall"], a["wall"]) for _, c, a in pairs)

    def fmt_k(v: int) -> str:
        if v >= 1_000_000:
            return f"{v/1_000_000:.2f}M"
        return f"{v/1_000:.1f}k"

    rows_svg = []
    for idx, (label, c, a) in enumerate(pairs):
        y = 110 + idx * 145
        c_tok_w = max(8, int(330 * c["tin"] / max(1, max_tin)))
        a_tok_w = max(8, int(330 * a["tin"] / max(1, max_tin)))
        tok_x = c["tin"] / max(1, a["tin"])

        c_rss_w = max(8, int(230 * c["rss"] / max(1, max_rss)))
        a_rss_w = max(8, int(230 * a["rss"] / max(1, max_rss)))
        rss_x = c["rss"] / max(0.1, a["rss"])

        rows_svg.append(f'''
  <g transform="translate(44,{y})">
    <rect x="0" y="0" width="1112" height="126" rx="14" fill="#0B1324" stroke="#1E293B"/>
    <text x="20" y="34" fill="#F8FAFC" font-family="system-ui,sans-serif" font-size="16" font-weight="700">{label}</text>
    <text x="20" y="58" fill="#34D399" font-family="ui-monospace,monospace" font-size="13" font-weight="700">Aether {a['pass']}/{a['total']} pass</text>
    <text x="20" y="80" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="13">Codex {c['pass']}/{c['total']} pass</text>
    <rect x="20" y="92" width="132" height="22" rx="6" fill="#064E3B"/>
    <text x="86" y="107" text-anchor="middle" fill="#6EE7B7" font-family="ui-monospace,monospace" font-size="12" font-weight="700">{tok_x:.1f}x fewer tok</text>

    <g transform="translate(185,18)">
      <text x="0" y="14" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">TOTAL INPUT TOKENS (12 TASKS)</text>
      <text x="0" y="42" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="11">Codex</text>
      <rect x="52" y="30" width="{c_tok_w}" height="18" rx="4" fill="#475569"/>
      <text x="{52 + c_tok_w + 8}" y="43" fill="#CBD5E1" font-family="ui-monospace,monospace" font-size="12">{fmt_k(c['tin'])}</text>
      <text x="0" y="72" fill="#22D3EE" font-family="ui-monospace,monospace" font-size="11" font-weight="700">Aether</text>
      <rect x="52" y="60" width="{a_tok_w}" height="18" rx="4" fill="#22D3EE"/>
      <text x="{52 + a_tok_w + 8}" y="73" fill="#67E8F9" font-family="ui-monospace,monospace" font-size="12" font-weight="700">{fmt_k(a['tin'])}</text>
    </g>

    <g transform="translate(620,18)">
      <text x="0" y="14" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">AVG PEAK RSS (MB) · {rss_x:.1f}x LOWER</text>
      <text x="0" y="42" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="11">Codex</text>
      <rect x="52" y="30" width="{c_rss_w}" height="18" rx="4" fill="#475569"/>
      <text x="{52 + c_rss_w + 8}" y="43" fill="#CBD5E1" font-family="ui-monospace,monospace" font-size="12">{c['rss']} MB</text>
      <text x="0" y="72" fill="#38BDF8" font-family="ui-monospace,monospace" font-size="11" font-weight="700">Aether</text>
      <rect x="52" y="60" width="{a_rss_w}" height="18" rx="4" fill="#38BDF8"/>
      <text x="{52 + a_rss_w + 8}" y="73" fill="#7DD3FC" font-family="ui-monospace,monospace" font-size="12" font-weight="700">{a['rss']} MB</text>
    </g>

    <g transform="translate(925,18)">
      <text x="0" y="14" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">WALL TIME (12 TASKS)</text>
      <text x="0" y="42" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="11">Codex</text>
      <rect x="52" y="30" width="{min(110, int(110 * c['wall'] / max(1, max_wall)))}" height="18" rx="4" fill="#475569"/>
      <text x="52" y="43" dx="{min(110, int(110 * c['wall'] / max(1, max_wall))) + 6}" fill="#CBD5E1" font-family="ui-monospace,monospace" font-size="11">{c['wall']:.0f}s</text>
      <text x="0" y="72" fill="#A78BFA" font-family="ui-monospace,monospace" font-size="11" font-weight="700">Aether</text>
      <rect x="52" y="60" width="{min(110, int(110 * a['wall'] / max(1, max_wall)))}" height="18" rx="4" fill="#A78BFA"/>
      <text x="52" y="73" dx="{min(110, int(110 * a['wall'] / max(1, max_wall))) + 6}" fill="#DDD6FE" font-family="ui-monospace,monospace" font-size="11" font-weight="700">{a['wall']:.0f}s</text>
    </g>
  </g>''')

    tok_all_x = combined_c["tin"] / max(1, combined_a["tin"])
    rss_all_x = combined_c["rss"] / max(0.1, combined_a["rss"])
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 620" width="1200" height="620" role="img" aria-label="Aider Polyglot 3-Model Benchmark Comparison">
  <rect width="1200" height="620" rx="18" fill="#070B14"/>
  <rect x="1.5" y="1.5" width="1197" height="617" rx="16.5" fill="none" stroke="#1E293B" stroke-width="2"/>
  <text x="44" y="46" fill="#F8FAFC" font-family="system-ui,sans-serif" font-size="22" font-weight="800">Aider Polyglot Subset · Codex CLI vs Aether (72 Runs)</text>
  <text x="44" y="72" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="14">12-task subset · reasoning_effort=medium, priority tier, .meta/ stripped, pristine tests restored (34/36 initial + 2 untouched Sol re-grades)</text>
  {"".join(rows_svg)}
  <g transform="translate(44,548)">
    <rect x="0" y="0" width="1112" height="48" rx="10" fill="#0F172A" stroke="#1E293B"/>
    <text x="20" y="30" fill="#E2E8F0" font-family="ui-monospace,monospace" font-size="14" font-weight="700">COMBINED (36 RUNS EACH):</text>
    <text x="255" y="30" fill="#34D399" font-family="ui-monospace,monospace" font-size="14" font-weight="700">Aether {combined_a['pass']}/{combined_a['total']}* ({combined_a['wall']:.0f}s)</text>
    <text x="465" y="30" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="14">vs Codex {combined_c['pass']}/{combined_c['total']} ({combined_c['wall']:.0f}s)</text>
    <text x="720" y="30" fill="#22D3EE" font-family="ui-monospace,monospace" font-size="14" font-weight="800">{tok_all_x:.2f}x fewer tokens</text>
    <text x="920" y="30" fill="#38BDF8" font-family="ui-monospace,monospace" font-size="14" font-weight="800">{rss_all_x:.2f}x lower RSS</text>
  </g>
</svg>
'''


def render_claude_chart(trio: dict) -> str:
    s = trio["stock"]
    w = trio["aether"]
    n = trio["aether-native"]
    entries = [
        ("Stock Claude Code (2.1.353)", s, "#475569", "#CBD5E1"),
        ("Aether Wrapper (wrap-claude 311bfa9)", w, "#22D3EE", "#67E8F9"),
        ("Aether Native Rust (aether run 311bfa9)", n, "#34D399", "#6EE7B7"),
    ]
    max_tin = max(e[1]["tin"] for e in entries)
    max_cost = max(e[1]["std_cost"] for e in entries)
    max_rss = max(e[1]["rss"] for e in entries)

    cards = []
    for idx, (title, d, bar_color, txt_color) in enumerate(entries):
        y = 110 + idx * 145
        w_tok = max(8, int(300 * d["tin"] / max(1, max_tin)))
        w_cost = max(8, int(230 * d["std_cost"] / max(0.01, max_cost)))
        w_rss = max(8, int(210 * d["rss"] / max(1, max_rss)))
        cards.append(f'''
  <g transform="translate(44,{y})">
    <rect x="0" y="0" width="1112" height="126" rx="14" fill="#0B1324" stroke="#1E293B"/>
    <text x="20" y="34" fill="#F8FAFC" font-family="system-ui,sans-serif" font-size="16" font-weight="700">{title}</text>
    <text x="20" y="60" fill="{txt_color}" font-family="ui-monospace,monospace" font-size="13" font-weight="700">{d['pass']}/{d['total']} PASS · {d['wall']:.1f}s</text>
    <text x="20" y="84" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="12">raw_in: {d['raw_in']} tok</text>

    <g transform="translate(275,24)">
      <text x="0" y="12" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">TOTAL INPUT TOKENS</text>
      <rect x="0" y="28" width="{w_tok}" height="22" rx="5" fill="{bar_color}"/>
      <text x="{w_tok + 10}" y="44" fill="{txt_color}" font-family="ui-monospace,monospace" font-size="13" font-weight="700">{d['tin']:,}</text>
      <text x="0" y="72" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="11">uncached: {d['unc']:,}</text>
    </g>

    <g transform="translate(650,24)">
      <text x="0" y="12" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">EST. API-EQUIV COST ($3/$3.75/$0.3/$15 LIST RATE)</text>
      <rect x="0" y="28" width="{w_cost}" height="22" rx="5" fill="{bar_color}"/>
      <text x="{w_cost + 10}" y="44" fill="{txt_color}" font-family="ui-monospace,monospace" font-size="13" font-weight="700">${d['std_cost']:.4f}</text>
      <text x="0" y="72" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="11">output: {d['out']:,} tok</text>
    </g>

    <g transform="translate(955,24)">
      <text x="0" y="12" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="12" font-weight="600">AVG PEAK RSS</text>
      <rect x="0" y="28" width="{w_rss * 0.55:.0f}" height="22" rx="5" fill="{bar_color}"/>
      <text x="0" y="72" fill="{txt_color}" font-family="ui-monospace,monospace" font-size="14" font-weight="700">{d['rss']} MB</text>
    </g>
  </g>''')

    tok_x = s["tin"] / max(1, w["tin"])
    cost_x = s["std_cost"] / max(0.01, w["std_cost"])
    cost_cut_pct = (1.0 - w["std_cost"] / max(0.0001, s["std_cost"])) * 100.0
    rss_x = s["rss"] / max(0.1, n["rss"])
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 620" width="1200" height="620" role="img" aria-label="Claude Sonnet-5-5 3-Way Polyglot Benchmark">
  <rect width="1200" height="620" rx="18" fill="#070B14"/>
  <rect x="1.5" y="1.5" width="1197" height="617" rx="16.5" fill="none" stroke="#1E293B" stroke-width="2"/>
  <text x="44" y="46" fill="#F8FAFC" font-family="system-ui,sans-serif" font-size="22" font-weight="800">Aider Polyglot Subset · Stock Claude Code vs Wrapper vs Native (36 Runs)</text>
  <text x="44" y="72" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="14">claude-sonnet-5-5 · personal MCP/settings stripped · public list-rate cost estimate (not invoiced bill)</text>
  {"".join(cards)}
  <g transform="translate(44,548)">
    <rect x="0" y="0" width="1112" height="48" rx="10" fill="#0F172A" stroke="#1E293B"/>
    <text x="20" y="30" fill="#34D399" font-family="ui-monospace,monospace" font-size="14" font-weight="700">ALL 36/36 PASS ·</text>
    <text x="175" y="30" fill="#22D3EE" font-family="ui-monospace,monospace" font-size="14" font-weight="800">Wrapper: {tok_x:.2f}x fewer input tokens · {cost_x:.2f}x est. cost↓ (-{cost_cut_pct:.1f}%)</text>
    <text x="805" y="30" fill="#6EE7B7" font-family="ui-monospace,monospace" font-size="14" font-weight="800">Native Rust: {rss_x:.2f}x lower RSS (21 MB Py)</text>
  </g>
</svg>
'''


def render_arch_svg() -> str:
    return '''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 360" width="1200" height="360" role="img" aria-label="Aether 5-Crate Architecture">
  <rect width="1200" height="360" rx="18" fill="#070B14"/>
  <rect x="1.5" y="1.5" width="1197" height="357" rx="16.5" fill="none" stroke="#1E293B" stroke-width="2"/>
  <text x="44" y="44" fill="#F8FAFC" font-family="system-ui,sans-serif" font-size="22" font-weight="800">Aether 5-Crate Pipeline Architecture</text>
  <text x="44" y="68" fill="#94A3B8" font-family="system-ui,sans-serif" font-size="14">Zero hidden runtime bloat: single 4.8 MB Rust binary from OAuth PKCE vault to sandboxed execution</text>

  <g transform="translate(44,98)">
    <rect x="0" y="0" width="250" height="215" rx="14" fill="#0B1324" stroke="#22D3EE" stroke-opacity="0.45"/>
    <text x="20" y="34" fill="#22D3EE" font-family="ui-monospace,monospace" font-size="15" font-weight="800">1. aether-auth</text>
    <text x="20" y="64" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• Official Sign in with ChatGPT</text>
    <text x="20" y="88" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• OpenRouter PKCE &amp; Device Flow</text>
    <text x="20" y="112" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• AES-256-GCM 0600 Vault</text>
    <text x="20" y="136" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• Single-flight refresh &amp; 401/429</text>
    <text x="20" y="160" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• Official CLI Wrapper Boundary</text>
    <text x="20" y="192" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="11">pool.rs · vault.rs · pkce.rs</text>
  </g>

  <text x="307" y="210" fill="#475569" font-family="ui-monospace,monospace" font-size="24" font-weight="800">-&gt;</text>

  <g transform="translate(340,98)">
    <rect x="0" y="0" width="250" height="215" rx="14" fill="#0B1324" stroke="#38BDF8" stroke-opacity="0.45"/>
    <text x="20" y="34" fill="#38BDF8" font-family="ui-monospace,monospace" font-size="15" font-weight="800">2. aether-core + wire</text>
    <text x="20" y="64" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• 538-token Turn-0 Prompt</text>
    <text x="20" y="88" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• Append-only JSONL DAG</text>
    <text x="20" y="112" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• Rolling Cache &amp; Sticky KV</text>
    <text x="20" y="136" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• 4 Multimodal SSE Protocols</text>
    <text x="20" y="160" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• BLAKE3 content-addressed blobs</text>
    <text x="20" y="192" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="11">session.rs · client.rs · sse.rs</text>
  </g>

  <text x="603" y="210" fill="#475569" font-family="ui-monospace,monospace" font-size="24" font-weight="800">-&gt;</text>

  <g transform="translate(636,98)">
    <rect x="0" y="0" width="250" height="215" rx="14" fill="#0B1324" stroke="#A78BFA" stroke-opacity="0.45"/>
    <text x="20" y="34" fill="#A78BFA" font-family="ui-monospace,monospace" font-size="15" font-weight="800">3. aether-exec</text>
    <text x="20" y="64" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• macOS Seatbelt + PolicyGate</text>
    <text x="20" y="88" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• Parallel JoinSet read batching</text>
    <text x="20" y="112" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• Smart spill (16KB / 320 lines)</text>
    <text x="20" y="136" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• Hashline atomic patching</text>
    <text x="20" y="160" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• (turn, call) receipt ledger</text>
    <text x="20" y="192" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="11">executor.rs · sandbox.rs · patch.rs</text>
  </g>

  <text x="899" y="210" fill="#475569" font-family="ui-monospace,monospace" font-size="24" font-weight="800">-&gt;</text>

  <g transform="translate(932,98)">
    <rect x="0" y="0" width="224" height="215" rx="14" fill="#0B1324" stroke="#34D399" stroke-opacity="0.45"/>
    <text x="20" y="34" fill="#34D399" font-family="ui-monospace,monospace" font-size="15" font-weight="800">4. aether-cli</text>
    <text x="20" y="64" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• aether setup &amp; doctor</text>
    <text x="20" y="88" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• aether wrap-claude / mcp-tools</text>
    <text x="20" y="112" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• Skydive mpdecimate video grid</text>
    <text x="20" y="136" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• aether serve (NDJSON-RPC)</text>
    <text x="20" y="160" fill="#E2E8F0" font-family="system-ui,sans-serif" font-size="13">• StreamClosed recovery</text>
    <text x="20" y="192" fill="#94A3B8" font-family="ui-monospace,monospace" font-size="11">main.rs · agent.rs · mcp.rs</text>
  </g>
</svg>
'''


def main() -> None:
    ASSETS.mkdir(parents=True, exist_ok=True)
    DOCS_ASSETS.mkdir(parents=True, exist_ok=True)

    pairs = []
    comb_c = {"pass": 0, "total": 0, "wall": 0.0, "rss_sum": 0.0, "rss_n": 0, "tin": 0, "unc": 0, "out": 0}
    comb_a = {"pass": 0, "total": 0, "wall": 0.0, "rss_sum": 0.0, "rss_n": 0, "tin": 0, "unc": 0, "out": 0}

    for slug, label in MODELS:
        c, a = load_model_pair(slug)
        pairs.append((label, c, a))
        for dst, src in [(comb_c, c), (comb_a, a)]:
            dst["pass"] += src["pass"]
            dst["total"] += src["total"]
            dst["wall"] += src["wall"]
            dst["rss_sum"] += src["rss"] * max(1, src["total"])
            dst["rss_n"] += max(1, src["total"])
            dst["tin"] += src["tin"]
            dst["unc"] += src["unc"]
            dst["out"] += src["out"]

    comb_c_agg = {**comb_c, "rss": round(comb_c["rss_sum"] / max(1, comb_c["rss_n"]), 1)}
    comb_a_agg = {**comb_a, "rss": round(comb_a["rss_sum"] / max(1, comb_a["rss_n"]), 1)}
    trio = load_claude_trio()

    files = {
        "hero-banner.svg": render_hero_banner(comb_c_agg, comb_a_agg),
        "bench-polyglot.svg": render_polyglot_chart(pairs, comb_c_agg, comb_a_agg),
        "bench-claude.svg": render_claude_chart(trio),
        "bench-architecture.svg": render_arch_svg(),
    }
    for name, content in files.items():
        (ASSETS / name).write_text(content)
        (DOCS_ASSETS / name).write_text(content)
        print(f"Generated {ASSETS / name} and {DOCS_ASSETS / name}")


if __name__ == "__main__":
    main()
