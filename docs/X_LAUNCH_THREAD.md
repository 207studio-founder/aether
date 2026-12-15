# X Launch Thread (English)

Attach `./assets/hero-banner.svg` on Tweet 1 and `./assets/bench-polyglot.svg` on Tweet 2 (convert SVGs to high-DPI PNG or upload directly from the GitHub Pages screenshots).

---

## Tweet 1 (Lead Post — 1-Line Hook)

Most AI coding CLIs burn 20,000 tokens just saying hello—so we stripped the agent harness down to 538 tokens in a 4.6 MB Rust binary and beat Codex CLI using 11.2x fewer input tokens, 6.9x lower RAM, and 1.62x faster wall time.

Meet **Aether (`v0.1.0`)**: an open-source, OAuth & BYOK universal coding agent harness, MIT-licensed.

https://github.com/207studio-founder/aether

---

## Tweet 2 (3-Model Polyglot Benchmark Proof)

We ran 72 controlled head-to-head runs across 12 Rust/Go/Python tasks (`Aider Polyglot`) on the exact same 3 models (`gpt-6.1-terra`, `gpt-6.2-sol`, `gpt-6.3-astra`, locked `reasoning_effort=medium`):

Codex CLI vs Aether:
- Input tokens: 5,082,163 -> **452,408 (11.23x fewer, -91.1%)**
- Avg peak RSS: 518.37 MB -> **75.22 MB (6.89x lower)**
- Total wall time: 1,133.25s -> **699.59s (1.62x faster)**
- Pass rate: 36/36 vs **34/36** (`12/12` on `gpt-6.1-terra`, `12/12` on `gpt-6.3-astra`, `10/12` on `gpt-6.2-sol`)

---

## Tweet 3 (How We Got the Token & Speed Multiplier)

Why did the exact same LLMs run 1.62x faster with 91% fewer input tokens?
1. **538-token Turn-0**: 227-tok prompt + 3 tools (`sh`, atomic hashline `patch`, DAG `ctx`)
2. **Smart spill compaction**: keeps 16KB / 320-line source reads inline (zero `sed` ping-pong) while hashing giant compiler logs into `blob://`
3. **Append-only JSONL DAG + `prompt_cache_key`**: preserves KV cache prefixes instead of busting cache mid-session
4. **2.10 ms cold start / 3.41 MB RSS** static Rust binary

---

## Tweet 4 (Official OAuth + Hardened Security)

Zero private token scraping: Aether uses OpenAI's official `"Sign in with ChatGPT"` dynamic PKCE OAuth (`dynamic_agent_client` + RFC 8707 `resource`), OpenRouter PKCE, Device Flow, or `--key-stdin` stored in an AES-256-GCM `0600` vault.

Pre-OSS hardened by two independent red-team audits, wrapped in macOS Seatbelt sandboxing & idempotent `(turn_id, call_seq)` receipts.

---

## Tweet 5 (Install CTA)

Try it in 30 seconds:

```sh
curl -fsSL https://raw.githubusercontent.com/207studio-founder/aether/main/install.sh | sh
aether setup
```

Interactive 72-run benchmark explorer & docs:
https://207studio-founder.github.io/aether/

Repo (MIT):
https://github.com/207studio-founder/aether
