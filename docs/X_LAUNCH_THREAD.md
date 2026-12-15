# Final X Launch Drafts (`@207_studio`) — Review Before Posting

All detailed methodology, fairness controls, Sol re-grade audit notes, Turn-0 `"OK"` probe counts, and Google CLI status live in the public repository (`bench/results/` & `docs/BENCHMARKS.md`), keeping the X timeline accurate, concise, and free of overclaims.

---

## Post 1 — English Final Launch Post
- **Media to attach**: `docs/assets/aether-launch.mp4` (built & visually self-audited by Aether + `gpt-6.3-astra`)

```text
Codex CLI and Claude Code burn ~19,000 input tokens just replying "OK"—even with personal MCPs and user settings stripped (21k–33k with default config).

So we built Aether (v0.1.0, MIT) — a 4.8 MB static Rust agent harness with a 538-token Turn-0 footprint (476 API tokens on "OK"), official OAuth PKCE, official CLI wrapping, and Skydive-style delta video compression.

108 controlled runs on a 12-task Aider Polyglot subset (Rust / Go / Python, same models):

vs Codex CLI (72 runs · Terra, Sol, Astra):
• Verified pass (12-task subset): 36/36 vs 36/36 (34/36 initial + 2 untouched Sol Rust re-grades after a host build-lock timeout; full audit in repo)
• Input tokens: 11.23x fewer (5.08M -> 452k)
• Avg peak RSS: 6.89x lower (518 MB -> 75 MB)
• Wall time: 1.62x faster (1,133s -> 700s)

vs Stock Claude Code (36 runs · claude-sonnet-5-5):
• Pass (12-task subset): 12/12 vs 12/12
• Input tokens (`aether wrap-claude`): 5.34x fewer (846k -> 158k)
• Est. API-equiv cost (public list rate): 2.08x lower ($0.96 -> $0.46, -51.9%; CLI-reported est. $0.75 -> $0.36)
• Native Rust RSS (`aether run`): 2.55x lower (206 MB -> 81 MB; 21 MB on Python)

Even this launch motion graphic was designed and visually self-audited by Aether + gpt-6.3-astra.

Repo: https://github.com/207studio-founder/aether
Raw logs & audit notes: https://github.com/207studio-founder/aether/tree/main/bench/results
Dashboard: https://207studio-founder.github.io/aether/
```

---

## Post 2 — English Witty Quote Repost (Quoting Post 1)

```text
Honestly, I'm broke so I couldn't run a massive eval suite... 😅

108 runs across a 12-task Polyglot subset on a single 16GB Mac mini is everything my wallet allowed.

Rich devs with spare API credits — please give Aether a spin on full Polyglot or SWE-bench and roast it with your results! 🙏
All raw JSON logs, re-grade audits, and pricing assumptions are 100% public in the repo.
```

---

## Post 3 — Korean Final Launch Post
- **Media to attach**: `docs/assets/aether-launch.mp4` (built & visually self-audited by Aether + `gpt-6.3-astra`)

```text
Codex CLI와 Claude Code는 개인 설정과 MCP를 전부 꺼도 "OK" 한마디에 약 19,000토큰을 태웁니다(기본 설정 기준 2.1만~3.3만 토큰).

그래서 첫 턴 538토큰("OK" 실측 476토큰) · 4.8 MB 정적 Rust 바이너리 오픈소스 하네스 Aether (v0.1.0, MIT)를 만들었습니다. (공식 OAuth PKCE · 공식 CLI 래퍼 · Skydive식 델타 비디오 압축 탑재)

동일 모델 · 동일 조건 Aider Polyglot 12과제 서브셋 108회 실측:

vs Codex CLI (72회 · Terra / Sol / Astra):
• 12과제 서브셋 검증 통과: 36/36 vs 36/36 (초기 34/36 + 호스트 빌드락 타임아웃 Sol Rust 2건 무수정 원본 재채점 포함, 감사 로그 공개)
• 입력 토큰: 11.23배 절감 (508만 -> 45.2만)
• 평균 피크 RAM: 6.89배 절감 (518 MB -> 75 MB)
• 소요 시간: 1.62배 단축 (1,133s -> 700s)

vs Stock Claude Code (36회 · claude-sonnet-5-5):
• 12과제 서브셋 통과: 12/12 vs 12/12
• 입력 토큰(`aether wrap-claude`): 5.34배 절감 (84.6만 -> 15.8만)
• 공개 API 단가 환산 추정치: 2.08배 절감 ($0.96 -> $0.46, -51.9% · CLI 자체 추정 $0.75 -> $0.36)
• 네이티브 Rust RAM(`aether run`): 2.55배 절감 (206 MB -> 81 MB · Python 21 MB)

첨부된 런칭 모션 그래픽까지 Aether + gpt-6.3-astra가 직접 만들고 자기 눈으로 검수했습니다.

GitHub: https://github.com/207studio-founder/aether
원본 로그·재채점 감사 기록: https://github.com/207studio-founder/aether/tree/main/bench/results
대시보드: https://207studio-founder.github.io/aether/
```

---

## Post 4 — Korean Witty Quote Repost (Quoting Post 3)

```text
솔직히 거지라서 벤치 많이 못 돌렸슴다... 😅

맥미니 16GB 한 대로 12과제 서브셋 108회 돌린 게 지갑 한계였습니다.

API 크레딧 넉넉하신 부자 개발자분들, Aether 직접 한 번 써보시고 풀 Polyglot / SWE-bench 후기 남겨주시면 감사하겠습니다 🙏
원본 벤치 로그, 재채점 기록, 비용 산출 근거까지 레포 `bench/results/`에 전부 공개해뒀습니다.
```
