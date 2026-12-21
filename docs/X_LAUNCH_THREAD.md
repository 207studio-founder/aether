# X (Twitter) Launch Drafts (`@207_studio`) — Verified `311bfa9+`

All benchmark numbers below match committed raw JSON logs in `bench/results/` and the live interactive explorer (`https://207studio-founder.github.io/aether/`).

## Media Assets
- **Launch Film (`67.5s`, `1920×1080`, `30 fps` H.264 BT.709 + 48 kHz AAC, `11.8 MB`)**: `docs/assets/aether-launch.mp4` (`promo/aether-launch.mp4`)
  - Directed, rendered, and visually self-audited by **Claude Mythos 5.2** running inside `aether wrap-claude` (`311bfa9`, Kernel OS Seatbelt + `--done-check`), voiced via ElevenLabs.
- **Poster / Quote Card (`1920×1080`)**: `docs/assets/hero-poster.png` (`promo/poster.png`)
- **GitHub Social Preview (`1280×640`)**: `docs/media/social-preview.png`

---

## Post 1 — English Launch Post (attach `docs/assets/aether-launch.mp4`)

```text
Most coding CLIs are built for humans at a terminal.
Aether is not.

It's an open-source Rust execution harness built purely for agent swarms.

Human CLIs ship ~18k–20k tokens of Turn-0 bloat and burn 158–437 MB RAM per worker. Spawn 16 workers and your machine chokes before work begins.

Aether (v0.1.0, MIT):
• 2.33 ms cold start · 3.94 MB idle RSS · 202 Turn-0 tokens
• 1-tool `exec` + kernel OS Seatbelt sandboxes
• Isolated per-run ledgers (`note`) & detached `bg` jobs
• Deterministic `--done-check` exit gates + persistent `--resume`
• Mid-stream 503 retry (`retry-after`) & 401/403 account pool quarantine

Fresh 12-task Polyglot benchmarks (100% pass):
• vs Codex CLI (`gpt-6.3-astra`): 12.35× fewer input tokens, 1.32× faster (12/12 sweep), 4.29× lower RAM (19.7× on Python)
• vs Claude Code (`claude-sonnet-5-5`, `wrap-claude`): 7.10× fewer input tokens, 1.17× faster, −55.6% est. cost

This launch film was directed, rendered & visually audited by Claude Mythos 5.2 running inside Aether itself.

MIT · Repo & raw logs: https://github.com/207studio-founder/aether
```

### Self-Reply (English)
```text
Interactive benchmark explorer + all 108 raw JSON task logs (personal MCPs & settings stripped on every baseline, interleaved AB/BA):
https://207studio-founder.github.io/aether/

Zero domain logic. Zero git/cargo heuristics. Just the missing OS-level substrate for autonomous coding swarms.
```

---

## Post 2 — Korean Launch Post (attach `docs/assets/aether-launch.mp4`)

```text
대부분의 코딩 CLI는 터미널 앞에 앉은 '사람'을 위해 만들어졌습니다.
Aether는 다릅니다.

처음부터 '자율 에이전트 스웜' 개발만을 위해 설계한 순수 Rust 실행 하네스입니다.

사람용 CLI는 "OK" 한마디에도 1.8만~2만 토큰의 Turn-0 오버헤드와 워커당 158~437 MB RAM을 태웁니다. 스웜 워커 16개만 띄워도 코드 한 줄 쓰기 전에 머신이 버벅입니다.

Aether (v0.1.0, MIT):
• 콜드 스타트 2.33 ms · 유휴 RSS 3.94 MB · Turn-0 202 토큰
• 단일 `exec` 도구 + 커널 OS Seatbelt 샌드박스
• 실행별 격리 레저(`note`) & 분리 백그라운드 작업(`bg`)
• 결정론적 `--done-check` 종료 게이트 + 세션 `--resume`
• 스트리밍 중 503 자동 재시도(`retry-after`) & 401/403 계정 풀 격리

신규 12과제 Polyglot 실측 (전원 100% 통과):
• vs Codex CLI (`gpt-6.3-astra`): 입력 토큰 12.35배↓ · 12/12 전 과제 속도 승(1.32배↑) · 평균 RAM 4.29배↓ (Python 19.7배↓)
• vs Claude Code (`claude-sonnet-5-5`, `wrap-claude`): 입력 토큰 7.10배↓ · 속도 1.17배↑ · 추정 비용 −55.6%

이 영상 역시 Claude Mythos 5.2가 Aether 위에서 직접 연출·렌더링·시각 검수까지 끝낸 결과물입니다.

MIT · 원본 로그 전체 공개: https://github.com/207studio-founder/aether
```

### Self-Reply (Korean)
```text
108회 전체 실측 원본 JSON 로그와 인터랙티브 벤치마크 대시보드:
https://207studio-founder.github.io/aether/

도메인·Git·Cargo 휴리스틱 0줄.
에이전트 스웜에 꼭 필요한 OS 레벨 실행 프리미티브만 남겼습니다.
```
