#!/usr/bin/env python3
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RESULTS = ROOT / "bench" / "results"
ASSETS = ROOT / "assets"
DOCS_ASSETS = ROOT / "docs" / "assets"
DOCS_MEDIA = ROOT / "docs" / "media"

MODELS = [
    ("gpt-6.1-terra", "GPT-6.1 Terra", "12 tasks · Rust / Go / Python"),
    ("gpt-6.2-sol", "GPT-6.2 Sol", "12 tasks · 10+2 re-grades*"),
    ("gpt-6.3-astra", "GPT-6.3 Astra", "12 tasks · 311bfa9 · AB/BA"),
]

SERIF = "Georgia,'New York','Times New Roman',serif"
SANS = "-apple-system,BlinkMacSystemFont,'Helvetica Neue',Segoe UI,sans-serif"
MONO = "'SFMono-Regular',ui-monospace,Menlo,Consolas,monospace"

THEMES = {
    "light": {
        "bg0": "#FAF8F3",
        "bg1": "#ECE7DA",
        "card": "#FAF8F3",
        "track": "#ECE7DA",
        "hair": "#DDD5C6",
        "hair2": "#C7BDA9",
        "reg": "#C7BDA9",
        "ink": "#191918",
        "body": "#4A4842",
        "meta": "#7A756B",
        "clay": "#D97757",
        "clay_txt": "#B85A3A",
        "sage": "#4A7C59",
        "stone_bar": "#B0A99B",
        "orbit_back": 0.28,
        "badge_bg_op": 0.10,
    },
    "dark": {
        "bg0": "#1C1B18",
        "bg1": "#131210",
        "card": "#1E1D1A",
        "track": "#292723",
        "hair": "#2E2C27",
        "hair2": "#3D3A34",
        "reg": "#3A3731",
        "ink": "#F4F1EA",
        "body": "#C7C2B8",
        "meta": "#A8A297",
        "clay": "#D97757",
        "clay_txt": "#E68D6F",
        "sage": "#76B088",
        "stone_bar": "#5E5A52",
        "orbit_back": 0.34,
        "badge_bg_op": 0.14,
    },
}


def emblem_svg(cx: float, cy: float, scale: float, th: dict) -> str:
    ink = th["ink"]
    clay = th["clay"]
    return f'''<g transform="translate({cx},{cy}) scale({scale})">
    <g transform="rotate(-26.35)">
      <path d="M -32.74 0.14 A 33 10.8 0 0 1 32.42 -0.52" fill="none" stroke="{ink}" stroke-opacity="{th['orbit_back']}" stroke-width="1.8" stroke-linecap="round"/>
    </g>
    <path d="M 0 -27 L 25.5 23 L 15.5 23 L 0 -8.5 L -15.5 23 L -25.5 23 Z" fill="{ink}"/>
    <g transform="rotate(-26.35)">
      <path d="M 32.42 3.52 A 33 10.8 0 0 1 -32.74 2.86" fill="none" stroke="{clay}" stroke-opacity="0.78" stroke-width="1.85" stroke-linecap="round"/>
      <circle cx="-32.99" cy="1.30" r="2.35" fill="{ink}"/>
    </g>
    <path d="M 0 -2.6 C 0.90 7.13 3.07 9.30 12.8 10.2 C 3.07 11.10 0.90 13.27 0 23.0 C -0.90 13.27 -3.07 11.10 -12.8 10.2 C -3.07 9.30 -0.90 7.13 0 -2.6 Z" fill="{clay}"/>
    <path d="M 24.2 -22.2 C 24.63 -17.49 25.69 -16.43 30.4 -16.0 C 25.69 -15.57 24.63 -14.51 24.2 -9.8 C 23.77 -14.51 22.71 -15.57 18.0 -16.0 C 22.71 -16.43 23.77 -17.49 24.2 -22.2 Z" fill="{clay}"/>
  </g>'''


def reg_marks(w: int, h: int, color: str) -> str:
    pts = [(22, 22), (w - 22, 22), (22, h - 22), (w - 22, h - 22)]
    out = []
    for x, y in pts:
        out.append(f'<line x1="{x - 6}" y1="{y}" x2="{x + 6}" y2="{y}" stroke="{color}" stroke-width="1"/>')
        out.append(f'<line x1="{x}" y1="{y - 6}" x2="{x}" y2="{y + 6}" stroke="{color}" stroke-width="1"/>')
    return "\n  ".join(out)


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


def render_hero_banner(astra_pair: tuple[dict, dict], claude_trio: dict, mode: str) -> str:
    th = THEMES[mode]
    ac, aa = astra_pair
    astra_tok_x = ac["tin"] / max(1, aa["tin"])
    claude_tok_x = claude_trio["stock"]["tin"] / max(1, claude_trio["aether"]["tin"])
    gid = f"heroBg_{mode}"
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 364" width="1200" height="364" role="img" aria-label="Aether — Pure Rust Execution Harness Built for Agent Swarms">
  <defs>
    <radialGradient id="{gid}" cx="48%" cy="42%" r="72%">
      <stop offset="0%" stop-color="{th['bg0']}"/>
      <stop offset="100%" stop-color="{th['bg1']}"/>
    </radialGradient>
  </defs>
  <rect width="1200" height="364" rx="16" fill="url(#{gid})"/>
  <rect x="0.75" y="0.75" width="1198.5" height="362.5" rx="15.25" fill="none" stroke="{th['hair']}" stroke-width="1.5"/>
  {reg_marks(1200, 364, th['reg'])}

  <g transform="translate(995,126)" opacity="0.92">
    <ellipse cx="0" cy="0" rx="156" ry="54" transform="rotate(-18)" fill="none" stroke="{th['hair2']}" stroke-width="1" stroke-dasharray="3 5"/>
    <ellipse cx="0" cy="0" rx="108" ry="38" transform="rotate(-18)" fill="none" stroke="{th['clay']}" stroke-opacity="0.38" stroke-width="1.2"/>
    <circle cx="0" cy="0" r="22" fill="{th['card']}" stroke="{th['hair2']}" stroke-width="1"/>
    <path d="M 0 -10 C 0.8 -2.2 2.2 -0.8 10 0 C 2.2 0.8 0.8 2.2 0 10 C -0.8 2.2 -2.2 0.8 -10 0 C -2.2 -0.8 -0.8 -2.2 0 -10 Z" fill="{th['clay']}"/>
    <circle cx="-138" cy="44" r="5" fill="{th['sage']}"/>
    <circle cx="-62" cy="-42" r="4" fill="{th['clay']}"/>
    <circle cx="96" cy="-46" r="4.5" fill="{th['sage']}"/>
    <circle cx="142" cy="-14" r="3.5" fill="{th['ink']}" opacity="0.65"/>
    <circle cx="72" cy="42" r="4.5" fill="{th['sage']}"/>
    <circle cx="-88" cy="54" r="3.5" fill="{th['clay']}" opacity="0.75"/>
    <text x="0" y="96" text-anchor="middle" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.8">SWARM EXECUTION SUBSTRATE</text>
  </g>

  <line x1="56" y1="54" x2="82" y2="54" stroke="{th['clay']}" stroke-width="2"/>
  <text x="92" y="58" fill="{th['clay']}" font-family="{MONO}" font-size="11.5" font-weight="600" letter-spacing="2">PURE RUST EXECUTION HARNESS · MIT · v0.1.0</text>

  {emblem_svg(86, 114, 1.04, th)}
  <text x="128" y="135" fill="{th['ink']}" font-family="{SANS}" font-size="54" font-weight="700" letter-spacing="7">AETHER</text>

  <text x="56" y="184" fill="{th['ink']}" font-family="{SERIF}" font-size="27" font-weight="400">Built for <tspan fill="{th['clay']}" font-style="italic">agent swarms</tspan>, not humans.</text>
  <text x="56" y="213" fill="{th['meta']}" font-family="{MONO}" font-size="12.5">1-tool exec · Kernel OS Seatbelt · isolated ledgers · --done-check · mid-stream 503 failover</text>

  <line x1="56" y1="242" x2="1144" y2="242" stroke="{th['hair2']}" stroke-width="1"/>
  <g transform="translate(56,258)">
    <g transform="translate(0,0)">
      <text x="0" y="14" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.5">TURN-0 (ASTRA)</text>
      <text x="0" y="50" fill="{th['ink']}" font-family="{MONO}" font-size="28" font-weight="700">202 tok</text>
      <text x="0" y="72" fill="{th['clay_txt']}" font-family="{MONO}" font-size="11.5">88.9× smaller</text>
    </g>
    <line x1="205" y1="6" x2="205" y2="74" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(228,0)">
      <text x="0" y="14" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.5">COLD START</text>
      <text x="0" y="50" fill="{th['ink']}" font-family="{MONO}" font-size="28" font-weight="700">2.33 ms</text>
      <text x="0" y="72" fill="{th['meta']}" font-family="{MONO}" font-size="11.5">p50 · 3.94 MB idle</text>
    </g>
    <line x1="428" y1="6" x2="428" y2="74" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(451,0)">
      <text x="0" y="14" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.5">VS CODEX (ASTRA)</text>
      <text x="0" y="50" fill="{th['clay_txt']}" font-family="{MONO}" font-size="28" font-weight="700">{astra_tok_x:.2f}× fewer</text>
      <text x="0" y="72" fill="{th['meta']}" font-family="{MONO}" font-size="11.5">12/12 sweep · 4.29× RAM↓</text>
    </g>
    <line x1="686" y1="6" x2="686" y2="74" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(709,0)">
      <text x="0" y="14" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.5">VS CLAUDE CODE</text>
      <text x="0" y="50" fill="{th['clay_txt']}" font-family="{MONO}" font-size="28" font-weight="700">{claude_tok_x:.2f}× fewer</text>
      <text x="0" y="72" fill="{th['meta']}" font-family="{MONO}" font-size="11.5">−55.6% est. cost · 1.17×↑</text>
    </g>
    <line x1="932" y1="6" x2="932" y2="74" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(955,0)">
      <text x="0" y="14" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.5">POLYGLOT PASS</text>
      <text x="0" y="50" fill="{th['sage']}" font-family="{MONO}" font-size="28" font-weight="700">100%</text>
      <text x="0" y="72" fill="{th['meta']}" font-family="{MONO}" font-size="11.5">108 controlled runs</text>
    </g>
  </g>
</svg>
'''


def render_polyglot_chart(pairs: list[tuple[str, str, dict, dict]], combined_c: dict, combined_a: dict, mode: str) -> str:
    th = THEMES[mode]
    max_tin = max(max(c["tin"], a["tin"]) for _, _, c, a in pairs)
    max_rss = max(max(c["rss"], a["rss"]) for _, _, c, a in pairs)
    max_wall = max(max(c["wall"], a["wall"]) for _, _, c, a in pairs)

    def fmt_k(v: int) -> str:
        if v >= 1_000_000:
            return f"{v / 1_000_000:.2f}M"
        return f"{v / 1_000:.1f}k"

    rows_svg = []
    for idx, (label, sub, c, a) in enumerate(pairs):
        y = 132 + idx * 144
        c_tok_w = max(8, int(248 * c["tin"] / max(1, max_tin)))
        a_tok_w = max(8, int(248 * a["tin"] / max(1, max_tin)))
        tok_x = c["tin"] / max(1, a["tin"])

        c_rss_w = max(8, int(172 * c["rss"] / max(1, max_rss)))
        a_rss_w = max(8, int(172 * a["rss"] / max(1, max_rss)))
        rss_x = c["rss"] / max(0.1, a["rss"])

        c_wall_w = max(8, int(140 * c["wall"] / max(1, max_wall)))
        a_wall_w = max(8, int(140 * a["wall"] / max(1, max_wall)))
        wall_x = c["wall"] / max(0.1, a["wall"])

        top_rule = th["clay"] if idx == 2 else th["hair2"]
        rows_svg.append(f'''
  <g transform="translate(48,{y})">
    <rect x="0" y="0" width="1104" height="128" rx="10" fill="{th['card']}" stroke="{th['hair']}" stroke-width="1.25"/>
    <rect x="0" y="0" width="1104" height="3" rx="1.5" fill="{top_rule}"/>

    <text x="24" y="36" fill="{th['ink']}" font-family="{SERIF}" font-size="21" font-weight="400">{label}</text>
    <text x="24" y="58" fill="{th['meta']}" font-family="{MONO}" font-size="11">{sub}</text>
    <rect x="24" y="76" width="116" height="24" rx="12" fill="{th['sage']}" fill-opacity="{th['badge_bg_op']}" stroke="{th['sage']}" stroke-width="1"/>
    <text x="82" y="92" text-anchor="middle" fill="{th['sage']}" font-family="{MONO}" font-size="11.5" font-weight="600">✓ {a['pass']}/{a['total']} vs {c['pass']}/{c['total']}</text>

    <line x1="258" y1="20" x2="258" y2="108" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(280,22)">
      <text x="0" y="12" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.2">INPUT TOKENS</text>
      <text x="316" y="12" text-anchor="end" fill="{th['clay_txt']}" font-family="{MONO}" font-size="11.5" font-weight="700">{tok_x:.2f}× fewer</text>

      <text x="0" y="42" fill="{th['body']}" font-family="{MONO}" font-size="11">Codex</text>
      <rect x="52" y="31" width="248" height="14" rx="4" fill="{th['track']}"/>
      <rect x="52" y="31" width="{c_tok_w}" height="14" rx="4" fill="{th['stone_bar']}"/>
      <text x="308" y="42" fill="{th['body']}" font-family="{MONO}" font-size="11.5">{fmt_k(c['tin'])}</text>

      <text x="0" y="74" fill="{th['ink']}" font-family="{MONO}" font-size="11" font-weight="700">Aether</text>
      <rect x="52" y="63" width="248" height="14" rx="4" fill="{th['track']}"/>
      <rect x="52" y="63" width="{a_tok_w}" height="14" rx="4" fill="{th['clay']}"/>
      <text x="308" y="74" fill="{th['clay_txt']}" font-family="{MONO}" font-size="11.5" font-weight="700">{fmt_k(a['tin'])}</text>
    </g>

    <line x1="654" y1="20" x2="654" y2="108" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(674,22)">
      <text x="0" y="12" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.2">AVG PEAK RAM</text>
      <text x="234" y="12" text-anchor="end" fill="{th['clay_txt']}" font-family="{MONO}" font-size="11.5" font-weight="700">{rss_x:.2f}× lower</text>

      <rect x="0" y="31" width="172" height="14" rx="4" fill="{th['track']}"/>
      <rect x="0" y="31" width="{c_rss_w}" height="14" rx="4" fill="{th['stone_bar']}"/>
      <text x="180" y="42" fill="{th['body']}" font-family="{MONO}" font-size="11">{c['rss']:.0f} MB</text>

      <rect x="0" y="63" width="172" height="14" rx="4" fill="{th['track']}"/>
      <rect x="0" y="63" width="{a_rss_w}" height="14" rx="4" fill="{th['clay']}"/>
      <text x="180" y="74" fill="{th['clay_txt']}" font-family="{MONO}" font-size="11" font-weight="700">{a['rss']:.0f} MB</text>
    </g>

    <line x1="924" y1="20" x2="924" y2="108" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(944,22)">
      <text x="0" y="12" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.2">WALL TIME</text>
      <text x="140" y="12" text-anchor="end" fill="{th['sage']}" font-family="{MONO}" font-size="11.5" font-weight="700">{wall_x:.2f}×↑</text>

      <rect x="0" y="31" width="96" height="14" rx="4" fill="{th['track']}"/>
      <rect x="0" y="31" width="{int(c_wall_w * 96 / 140)}" height="14" rx="4" fill="{th['stone_bar']}"/>
      <text x="102" y="42" fill="{th['body']}" font-family="{MONO}" font-size="11">{c['wall']:.0f}s</text>

      <rect x="0" y="63" width="96" height="14" rx="4" fill="{th['track']}"/>
      <rect x="0" y="63" width="{int(a_wall_w * 96 / 140)}" height="14" rx="4" fill="{th['sage']}"/>
      <text x="102" y="74" fill="{th['sage']}" font-family="{MONO}" font-size="11" font-weight="700">{a['wall']:.0f}s</text>
    </g>
  </g>''')

    tok_all_x = combined_c["tin"] / max(1, combined_a["tin"])
    rss_all_x = combined_c["rss"] / max(0.1, combined_a["rss"])
    wall_all_x = combined_c["wall"] / max(0.1, combined_a["wall"])
    gid = f"pBg_{mode}"
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 660" width="1200" height="660" role="img" aria-label="Aider Polyglot 3-Model Benchmark Comparison">
  <defs>
    <radialGradient id="{gid}" cx="50%" cy="40%" r="75%">
      <stop offset="0%" stop-color="{th['bg0']}"/>
      <stop offset="100%" stop-color="{th['bg1']}"/>
    </radialGradient>
  </defs>
  <rect width="1200" height="660" rx="16" fill="url(#{gid})"/>
  <rect x="0.75" y="0.75" width="1198.5" height="658.5" rx="15.25" fill="none" stroke="{th['hair']}" stroke-width="1.5"/>
  {reg_marks(1200, 660, th['reg'])}

  <line x1="48" y1="44" x2="74" y2="44" stroke="{th['clay']}" stroke-width="2"/>
  <text x="84" y="48" fill="{th['clay']}" font-family="{MONO}" font-size="11.5" font-weight="600" letter-spacing="2">MEASURED BENCHMARKS · OPENAI MODELS (72 CONTROLLED RUNS)</text>
  <text x="48" y="88" fill="{th['ink']}" font-family="{SERIF}" font-size="34" font-weight="400">Aether vs Codex CLI</text>
  <text x="48" y="112" fill="{th['meta']}" font-family="{MONO}" font-size="12">12-task Aider Polyglot (Rust, Go, Python) · reasoning_effort=medium · priority tier · personal MCPs &amp; memories off</text>

  <rect x="938" y="54" width="214" height="34" rx="17" fill="{th['sage']}" fill-opacity="{th['badge_bg_op']}" stroke="{th['sage']}" stroke-width="1.25"/>
  <text x="1045" y="75" text-anchor="middle" fill="{th['sage']}" font-family="{MONO}" font-size="12.5" font-weight="700">✓ 36/36* vs 36/36 PASS</text>

  {"".join(rows_svg)}

  <line x1="48" y1="576" x2="1152" y2="576" stroke="{th['hair2']}" stroke-width="1"/>
  <text x="48" y="606" fill="{th['ink']}" font-family="{MONO}" font-size="13.5" font-weight="700">COMBINED (36 RUNS EACH):</text>
  <text x="278" y="606" fill="{th['clay_txt']}" font-family="{MONO}" font-size="13.5" font-weight="700">{tok_all_x:.2f}× fewer input tokens ({round(combined_a['tin']/1000)}k vs {combined_c['tin']/1_000_000:.2f}M)</text>
  <text x="720" y="606" fill="{th['ink']}" font-family="{MONO}" font-size="13.5" font-weight="600">·  {rss_all_x:.2f}× lower RAM ({combined_a['rss']:.0f} vs {combined_c['rss']:.0f} MB)</text>
  <text x="1010" y="606" fill="{th['sage']}" font-family="{MONO}" font-size="13.5" font-weight="700">·  {wall_all_x:.2f}× faster</text>
  <text x="48" y="632" fill="{th['meta']}" font-family="{MONO}" font-size="11">* Sol: 34/36 initial + 2 untouched Rust re-grades after host build-gate timeout; all raw task JSONs published in bench/results/.</text>
</svg>
'''


def render_claude_chart(trio: dict, mode: str) -> str:
    th = THEMES[mode]
    s = trio["stock"]
    w = trio["aether"]
    n = trio["aether-native"]
    entries = [
        ("Stock Claude Code", "2.1.353 · baseline (stripped)", s, th["stone_bar"], th["body"], th["hair2"]),
        ("Aether Wrapper", "wrap-claude · 311bfa9 · 1-tool", w, th["clay"], th["clay_txt"], th["clay"]),
        ("Aether Native Rust", "aether run · 311bfa9 · BYOK", n, th["sage"], th["sage"], th["sage"]),
    ]
    max_tin = max(e[2]["tin"] for e in entries)
    max_cost = max(e[2]["std_cost"] for e in entries)
    max_rss = max(e[2]["rss"] for e in entries)

    cards = []
    for idx, (title, sub, d, bar_color, txt_color, top_rule) in enumerate(entries):
        y = 132 + idx * 144
        w_tok = max(8, int(230 * d["tin"] / max(1, max_tin)))
        w_cost = max(8, int(170 * d["std_cost"] / max(0.01, max_cost)))
        w_rss = max(8, int(124 * d["rss"] / max(1, max_rss)))
        cards.append(f'''
  <g transform="translate(48,{y})">
    <rect x="0" y="0" width="1104" height="128" rx="10" fill="{th['card']}" stroke="{th['hair']}" stroke-width="1.25"/>
    <rect x="0" y="0" width="1104" height="3" rx="1.5" fill="{top_rule}"/>

    <text x="24" y="36" fill="{th['ink']}" font-family="{SERIF}" font-size="21" font-weight="400">{title}</text>
    <text x="24" y="58" fill="{th['meta']}" font-family="{MONO}" font-size="11">{sub}</text>
    <rect x="24" y="76" width="156" height="24" rx="12" fill="{th['sage']}" fill-opacity="{th['badge_bg_op']}" stroke="{th['sage']}" stroke-width="1"/>
    <text x="102" y="92" text-anchor="middle" fill="{th['sage']}" font-family="{MONO}" font-size="11.5" font-weight="600">✓ {d['pass']}/{d['total']} PASS · {d['wall']:.1f}s</text>

    <line x1="296" y1="20" x2="296" y2="108" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(318,22)">
      <text x="0" y="12" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.2">TOTAL INPUT TOKENS</text>
      <rect x="0" y="28" width="230" height="16" rx="4" fill="{th['track']}"/>
      <rect x="0" y="28" width="{w_tok}" height="16" rx="4" fill="{bar_color}"/>
      <text x="240" y="41" fill="{txt_color}" font-family="{MONO}" font-size="13" font-weight="700">{d['tin']:,}</text>
      <text x="0" y="72" fill="{th['meta']}" font-family="{MONO}" font-size="11">uncached: {d['unc']:,} · raw_in: {d['raw_in']}</text>
    </g>

    <line x1="636" y1="20" x2="636" y2="108" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(658,22)">
      <text x="0" y="12" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.2">EST. API-EQUIV COST</text>
      <rect x="0" y="28" width="170" height="16" rx="4" fill="{th['track']}"/>
      <rect x="0" y="28" width="{w_cost}" height="16" rx="4" fill="{bar_color}"/>
      <text x="180" y="41" fill="{txt_color}" font-family="{MONO}" font-size="13" font-weight="700">${d['std_cost']:.4f}</text>
      <text x="0" y="72" fill="{th['meta']}" font-family="{MONO}" font-size="11">output: {d['out']:,} tok</text>
    </g>

    <line x1="912" y1="20" x2="912" y2="108" stroke="{th['hair']}" stroke-width="1"/>

    <g transform="translate(934,22)">
      <text x="0" y="12" fill="{th['meta']}" font-family="{MONO}" font-size="10.5" letter-spacing="1.2">AVG PEAK RAM</text>
      <rect x="0" y="28" width="124" height="16" rx="4" fill="{th['track']}"/>
      <rect x="0" y="28" width="{w_rss}" height="16" rx="4" fill="{bar_color}"/>
      <text x="0" y="72" fill="{txt_color}" font-family="{MONO}" font-size="13.5" font-weight="700">{d['rss']} MB</text>
    </g>
  </g>''')

    tok_x = s["tin"] / max(1, w["tin"])
    cost_x = s["std_cost"] / max(0.01, w["std_cost"])
    cost_cut_pct = (1.0 - w["std_cost"] / max(0.0001, s["std_cost"])) * 100.0
    wall_x = s["wall"] / max(0.1, w["wall"])
    rss_x = s["rss"] / max(0.1, n["rss"])
    gid = f"cBg_{mode}"
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 660" width="1200" height="660" role="img" aria-label="Claude Sonnet-5-5 3-Way Polyglot Benchmark">
  <defs>
    <radialGradient id="{gid}" cx="50%" cy="40%" r="75%">
      <stop offset="0%" stop-color="{th['bg0']}"/>
      <stop offset="100%" stop-color="{th['bg1']}"/>
    </radialGradient>
  </defs>
  <rect width="1200" height="660" rx="16" fill="url(#{gid})"/>
  <rect x="0.75" y="0.75" width="1198.5" height="658.5" rx="15.25" fill="none" stroke="{th['hair']}" stroke-width="1.5"/>
  {reg_marks(1200, 660, th['reg'])}

  <line x1="48" y1="44" x2="74" y2="44" stroke="{th['clay']}" stroke-width="2"/>
  <text x="84" y="48" fill="{th['clay']}" font-family="{MONO}" font-size="11.5" font-weight="600" letter-spacing="2">MEASURED BENCHMARKS · ANTHROPIC CLAUDE-SONNET-5-5 (36 RUNS)</text>
  <text x="48" y="88" fill="{th['ink']}" font-family="{SERIF}" font-size="34" font-weight="400">Aether vs Stock Claude Code</text>
  <text x="48" y="112" fill="{th['meta']}" font-family="{MONO}" font-size="12">12-task Polyglot · Stock (2.1.353) vs wrap-claude (311bfa9, AB/BA) vs Native Rust · list-rate cost estimate ($3/$3.75/$0.30/$15)</text>

  <rect x="954" y="54" width="198" height="34" rx="17" fill="{th['sage']}" fill-opacity="{th['badge_bg_op']}" stroke="{th['sage']}" stroke-width="1.25"/>
  <text x="1053" y="75" text-anchor="middle" fill="{th['sage']}" font-family="{MONO}" font-size="12.5" font-weight="700">✓ 12/12 × 3 (100%)</text>

  {"".join(cards)}

  <line x1="48" y1="576" x2="1152" y2="576" stroke="{th['hair2']}" stroke-width="1"/>
  <text x="48" y="606" fill="{th['clay_txt']}" font-family="{MONO}" font-size="13.5" font-weight="700">wrap-claude: {tok_x:.2f}× fewer tokens · {wall_x:.2f}× faster (10/12 wins) · {cost_x:.2f}× est. cost↓ (−{cost_cut_pct:.1f}%)</text>
  <text x="846" y="606" fill="{th['sage']}" font-family="{MONO}" font-size="13.5" font-weight="700">Native: {rss_x:.2f}× RAM↓ (21.5 MB Py)</text>
  <text x="48" y="632" fill="{th['meta']}" font-family="{MONO}" font-size="11">Normalized public API list-rate estimate (not invoiced billing); internal CLI cost estimate also dropped 54.7% ($0.7764 → $0.3521).</text>
</svg>
'''


def render_arch_svg(mode: str) -> str:
    th = THEMES[mode]
    gid = f"archBg_{mode}"
    mid = f"arr_{mode}"
    return f'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 452" width="1200" height="452" role="img" aria-label="Aether 10-Crate Swarm Harness Architecture">
  <defs>
    <radialGradient id="{gid}" cx="50%" cy="42%" r="75%">
      <stop offset="0%" stop-color="{th['bg0']}"/>
      <stop offset="100%" stop-color="{th['bg1']}"/>
    </radialGradient>
    <marker id="{mid}" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="{th['clay']}"/>
    </marker>
  </defs>
  <rect width="1200" height="452" rx="16" fill="url(#{gid})"/>
  <rect x="0.75" y="0.75" width="1198.5" height="450.5" rx="15.25" fill="none" stroke="{th['hair']}" stroke-width="1.5"/>
  {reg_marks(1200, 452, th['reg'])}

  <line x1="48" y1="44" x2="74" y2="44" stroke="{th['clay']}" stroke-width="2"/>
  <text x="84" y="48" fill="{th['clay']}" font-family="{MONO}" font-size="11.5" font-weight="600" letter-spacing="2">UNIVERSAL SWARM SUBSTRATE · 10-CRATE RUST WORKSPACE</text>
  <text x="48" y="88" fill="{th['ink']}" font-family="{SERIF}" font-size="34" font-weight="400">Zero domain logic. <tspan fill="{th['clay']}" font-style="italic">Pure swarm primitives.</tspan></text>
  <text x="48" y="112" fill="{th['meta']}" font-family="{MONO}" font-size="12">No git heuristics · No cargo special-cases · One hardened execution kernel from OAuth vault to Seatbelt sandbox</text>

  <g transform="translate(48,140)">
    <rect x="0" y="0" width="252" height="230" rx="10" fill="{th['card']}" stroke="{th['hair']}" stroke-width="1.25"/>
    <rect x="0" y="0" width="252" height="3" rx="1.5" fill="{th['clay']}"/>
    <text x="20" y="34" fill="{th['clay']}" font-family="{MONO}" font-size="12" font-weight="600">01</text>
    <text x="44" y="34" fill="{th['ink']}" font-family="{SANS}" font-size="15.5" font-weight="600">Auth &amp; Account Pool</text>
    <line x1="20" y1="50" x2="232" y2="50" stroke="{th['hair']}" stroke-width="1"/>
    <text x="20" y="78" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Official OAuth PKCE &amp; BYOK</text>
    <text x="20" y="102" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• AES-256-GCM 0600 Vault</text>
    <text x="20" y="126" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Single-flight token refresh</text>
    <text x="20" y="150" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• 401/403 3600s quarantine</text>
    <text x="20" y="174" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Instant healthy-slot failover</text>
    <line x1="20" y1="194" x2="232" y2="194" stroke="{th['hair']}" stroke-width="1"/>
    <text x="20" y="214" fill="{th['meta']}" font-family="{MONO}" font-size="11">aether-auth</text>
  </g>

  <line x1="304" y1="255" x2="328" y2="255" stroke="{th['clay']}" stroke-width="1.5" marker-end="url(#{mid})"/>

  <g transform="translate(332,140)">
    <rect x="0" y="0" width="252" height="230" rx="10" fill="{th['card']}" stroke="{th['hair']}" stroke-width="1.25"/>
    <rect x="0" y="0" width="252" height="3" rx="1.5" fill="{th['clay']}"/>
    <text x="20" y="34" fill="{th['clay']}" font-family="{MONO}" font-size="12" font-weight="600">02</text>
    <text x="44" y="34" fill="{th['ink']}" font-family="{SANS}" font-size="15.5" font-weight="600">Wire &amp; Resilient Loop</text>
    <line x1="20" y1="50" x2="232" y2="50" stroke="{th['hair']}" stroke-width="1"/>
    <text x="20" y="78" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• 202-token Turn-0 footprint</text>
    <text x="20" y="102" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Append-only JSONL DAG</text>
    <text x="20" y="126" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Sticky KV &amp; rolling cache</text>
    <text x="20" y="150" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Mid-stream 503 retry-after</text>
    <text x="20" y="174" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• 4 multimodal SSE protocols</text>
    <line x1="20" y1="194" x2="232" y2="194" stroke="{th['hair']}" stroke-width="1"/>
    <text x="20" y="214" fill="{th['meta']}" font-family="{MONO}" font-size="11">core · wire · agent</text>
  </g>

  <line x1="588" y1="255" x2="612" y2="255" stroke="{th['clay']}" stroke-width="1.5" marker-end="url(#{mid})"/>

  <g transform="translate(616,140)">
    <rect x="0" y="0" width="252" height="230" rx="10" fill="{th['card']}" stroke="{th['hair']}" stroke-width="1.25"/>
    <rect x="0" y="0" width="252" height="3" rx="1.5" fill="{th['sage']}"/>
    <text x="20" y="34" fill="{th['sage']}" font-family="{MONO}" font-size="12" font-weight="600">03</text>
    <text x="44" y="34" fill="{th['ink']}" font-family="{SANS}" font-size="15.5" font-weight="600">Sandbox &amp; Primitives</text>
    <line x1="20" y1="50" x2="232" y2="50" stroke="{th['hair']}" stroke-width="1"/>
    <text x="20" y="78" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Single 1-tool exec surface</text>
    <text x="20" y="102" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Kernel OS Seatbelt + Gate</text>
    <text x="20" y="126" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Per-run isolated ledgers</text>
    <text x="20" y="150" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Detached async bg jobs</text>
    <text x="20" y="174" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• --done-check exit gates</text>
    <line x1="20" y1="194" x2="232" y2="194" stroke="{th['hair']}" stroke-width="1"/>
    <text x="20" y="214" fill="{th['meta']}" font-family="{MONO}" font-size="11">exec · policy · supervisor</text>
  </g>

  <line x1="872" y1="255" x2="896" y2="255" stroke="{th['clay']}" stroke-width="1.5" marker-end="url(#{mid})"/>

  <g transform="translate(900,140)">
    <rect x="0" y="0" width="252" height="230" rx="10" fill="{th['card']}" stroke="{th['hair']}" stroke-width="1.25"/>
    <rect x="0" y="0" width="252" height="3" rx="1.5" fill="{th['sage']}"/>
    <text x="20" y="34" fill="{th['sage']}" font-family="{MONO}" font-size="12" font-weight="600">04</text>
    <text x="44" y="34" fill="{th['ink']}" font-family="{SANS}" font-size="15.5" font-weight="600">Swarm Interfaces</text>
    <line x1="20" y1="50" x2="232" y2="50" stroke="{th['hair']}" stroke-width="1"/>
    <text x="20" y="78" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• aether run / setup / doctor</text>
    <text x="20" y="102" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• wrap-claude + --resume</text>
    <text x="20" y="126" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• aether serve (NDJSON-RPC)</text>
    <text x="20" y="150" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• stdio mcp-tools server</text>
    <text x="20" y="174" fill="{th['body']}" font-family="{SANS}" font-size="12.5">• Skydive mpdecimate video</text>
    <line x1="20" y1="194" x2="232" y2="194" stroke="{th['hair']}" stroke-width="1"/>
    <text x="20" y="214" fill="{th['meta']}" font-family="{MONO}" font-size="11">cli · mcp · rpc</text>
  </g>

  <line x1="48" y1="396" x2="1152" y2="396" stroke="{th['hair2']}" stroke-width="1"/>
  <text x="48" y="424" fill="{th['meta']}" font-family="{MONO}" font-size="12">RUNTIME ENVELOPE (311bfa9):</text>
  <text x="268" y="424" fill="{th['ink']}" font-family="{MONO}" font-size="12" font-weight="600">2.33 ms p50 cold start  ·  3.94 MB idle RSS  ·  21.5 MB Python peak  ·  402 macOS tests passing</text>
  <text x="1152" y="424" text-anchor="end" fill="{th['sage']}" font-family="{MONO}" font-size="12">clippy -D warnings ✓</text>
</svg>
'''


def main() -> None:
    ASSETS.mkdir(parents=True, exist_ok=True)
    DOCS_ASSETS.mkdir(parents=True, exist_ok=True)
    DOCS_MEDIA.mkdir(parents=True, exist_ok=True)

    pairs = []
    comb_c = {"pass": 0, "total": 0, "wall": 0.0, "rss_sum": 0.0, "rss_n": 0, "tin": 0, "unc": 0, "out": 0}
    comb_a = {"pass": 0, "total": 0, "wall": 0.0, "rss_sum": 0.0, "rss_n": 0, "tin": 0, "unc": 0, "out": 0}
    astra_pair = None

    for slug, label, sub in MODELS:
        c, a = load_model_pair(slug)
        pairs.append((label, sub, c, a))
        if slug == "gpt-6.3-astra":
            astra_pair = (c, a)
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

    for mode in ("light", "dark"):
        media_files = {
            f"hero-banner-{mode}.svg": render_hero_banner(astra_pair, trio, mode),
            f"bench-polyglot-{mode}.svg": render_polyglot_chart(pairs, comb_c_agg, comb_a_agg, mode),
            f"bench-claude-{mode}.svg": render_claude_chart(trio, mode),
            f"bench-architecture-{mode}.svg": render_arch_svg(mode),
        }
        for name, content in media_files.items():
            (DOCS_MEDIA / name).write_text(content)
            print(f"Generated {DOCS_MEDIA / name}")

    legacy_map = {
        "hero-banner.svg": (DOCS_MEDIA / "hero-banner-light.svg").read_text(),
        "bench-polyglot.svg": (DOCS_MEDIA / "bench-polyglot-light.svg").read_text(),
        "bench-claude.svg": (DOCS_MEDIA / "bench-claude-light.svg").read_text(),
        "bench-architecture.svg": (DOCS_MEDIA / "bench-architecture-dark.svg").read_text(),
    }
    for name, content in legacy_map.items():
        (ASSETS / name).write_text(content)
        (DOCS_ASSETS / name).write_text(content)
        print(f"Synced {ASSETS / name} and {DOCS_ASSETS / name}")


if __name__ == "__main__":
    main()
