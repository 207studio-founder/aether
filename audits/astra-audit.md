검토 결과, **현재 상태로는 오픈소스 공개 전 수정이 필요한 High 문제가 여러 건 있습니다.** 특히 샌드박스의 실패 시 동작, 신뢰하지 않은 저장소의 훅 실행, 도구 영수증 재사용, vault 동시 갱신이 우선입니다.

아래에서 **실행 관찰**로 표시한 항목을 제외하면, 결과는 소스와 호출 경로를 추적해 도출한 것이며 제시한 입력은 아직 실행하지 않은 회귀 테스트 사례입니다.

## Critical

확인된 Critical 항목은 없습니다. 이는 Critical 취약점이 없다는 보증은 아닙니다.

## High

1. **샌드박스를 사용할 수 없으면 셸이 제한 없이 실행됩니다.**  
   `Auto`는 Seatbelt 확인에 실패하면 일반 `/bin/sh`로 전환합니다. macOS가 아닌 플랫폼에서도 같은 경로를 사용하며, `check_shell`의 문자열 차단 목록은 우회 가능합니다. 예를 들어 ReadOnly 검사에서 `printf x >file`은 `" > "` 패턴에 걸리지 않습니다. 일반 Seatbelt 프로필도 파일 읽기와 네트워크는 기본 허용이므로 `patch/read`의 경계와 다릅니다. [shell.rs:41](../crates/aether-exec/src/shell.rs:41), [policy.rs:91](../crates/aether-exec/src/policy.rs:91), [sandbox.rs:20](../crates/aether-exec/src/sandbox.rs:20)  
   **테스트:** 격리된 작업공간에서 Seatbelt를 사용할 수 없게 한 뒤 `WorkspaceWrite`로 `printf x > ../outside`를 요청하고 실패해야 합니다. 현재 환경에서는 `sandbox-exec` 적용 자체가 `Operation not permitted`로 실패하는 것을 관찰했습니다.

2. **저장소의 훅 설정이 신뢰 확인 없이 샌드박스 밖에서 실행됩니다.**  
   작업공간의 `.aether/hooks.toml`을 자동으로 읽고, 첫 도구 호출 시 `pre_tool`을 별도의 `/bin/sh`로 실행합니다. 이 경로에는 `PolicyGate`나 Seatbelt가 적용되지 않습니다. 공격자가 관리하는 저장소를 열어 에이전트가 도구를 호출하면 사용자 권한으로 명령이 실행될 수 있습니다. [hooks.rs:32](../crates/aether-exec/src/hooks.rs:32), [hooks.rs:56](../crates/aether-exec/src/hooks.rs:56), [executor.rs:96](../crates/aether-exec/src/executor.rs:96)  
   **테스트:** `pre_tool = ["printf hook > /격리된_작업공간_밖/marker"]`인 저장소에서 ReadOnly 도구 호출을 실행합니다. 훅 신뢰 승인 또는 동일한 샌드박스 적용 전에는 marker가 생성되지 않아야 합니다.

3. **동일한 도구 인자는 작업 상태가 바뀌어도 이전 결과로 대체됩니다.**  
   영수증 키는 도구명·인자·epoch만 포함하고, 조회는 훅과 실제 실행보다 먼저 일어납니다. 따라서 파일 수정 후 같은 `patch/read`가 이전 내용을 반환하거나, 코드 변경 후 같은 `cargo test`가 예전 성공 결과를 반환할 수 있습니다. 영수증 기록 오류도 무시하므로 실제 부작용 후 기록이 실패하면 재시도에서 부작용이 중복될 수 있습니다. [executor.rs:78](../crates/aether-exec/src/executor.rs:78), [executor.rs:121](../crates/aether-exec/src/executor.rs:121), [task_state.rs:218](../crates/aether-core/src/task_state.rs:218)  
   **테스트:** `cargo test` 성공 → 실패하도록 소스 변경 → 동일 명령 재실행 시 실제 실패가 반환되는지 확인합니다. 논리적으로 같은 재시도인지와 같은 문자열의 새 호출인지를 구분해야 합니다.

4. **병렬 배치가 중복 부작용과 파일 경합을 허용합니다.**  
   모든 `sh` 호출을 병렬화하고, 영수증 조회와 실행 사이에 단일 실행 보장이 없습니다. 또한 patch의 쓰기 경합은 원본 경로 문자열만 비교하므로 `a.txt`와 `./a.txt`를 다른 파일로 취급하고, 읽기와 쓰기도 동시에 실행할 수 있습니다. [executor.rs:83](../crates/aether-exec/src/executor.rs:83), [executor.rs:134](../crates/aether-exec/src/executor.rs:134), [executor.rs:356](../crates/aether-exec/src/executor.rs:356)  
   **테스트:** 같은 배치에 `sleep 0.1; printf x >> counter` 두 개를 넣고 실행 횟수를 확인합니다. 별도로 `a.txt`와 `./a.txt`에 서로 다른 내용을 병렬 기록해 결과와 영수증 일관성을 검사합니다.

5. **vault의 동시 갱신으로 계정이나 암호화 키가 유실될 수 있습니다.**  
   계정별 refresh 잠금은 있지만 vault 전체의 `load → 수정 → 저장`에는 잠금이 없습니다. 서로 다른 두 계정의 refresh가 동시에 끝나면 한쪽 갱신이 사라질 수 있습니다. 최초 생성 시 두 호출이 각각 다른 키를 만들고 교체하는 경합도 가능해, 최종 키와 ciphertext가 서로 달라질 수 있습니다. [vault.rs:95](../crates/aether-auth/src/vault.rs:95), [vault.rs:146](../crates/aether-auth/src/vault.rs:146), [pool.rs:188](../crates/aether-auth/src/pool.rs:188)  
   **테스트:** 빈 vault에 두 계정을 동시에 추가하고, 별도로 만료된 A·B의 refresh 응답을 동시에 반환한 뒤 vault를 다시 열어 두 갱신이 모두 남는지 반복 검사합니다. 프로세스 간 동기화도 필요합니다.

6. **refresh와 계정 삭제·수정이 경합하면 삭제된 계정이 되살아납니다.**  
   refresh가 네트워크 응답을 기다리는 동안 `remove` 또는 `add_or_update`가 같은 계정을 바꿀 수 있습니다. 이후 refresh는 이전 레코드를 그대로 vault에 다시 저장합니다. 같은 계정의 refresh끼리만 직렬화한 것으로는 이 경합을 막지 못합니다. [pool.rs:75](../crates/aether-auth/src/pool.rs:75), [pool.rs:93](../crates/aether-auth/src/pool.rs:93), [pool.rs:158](../crates/aether-auth/src/pool.rs:158)  
   **테스트:** refresh 응답을 보류한 상태에서 계정을 삭제한 후 응답을 반환합니다. 프로세스를 재시작해도 삭제된 계정이 나타나지 않아야 합니다.

7. **끊긴 SSE 스트림의 미완료 도구 호출이 실행될 수 있습니다.**  
   EOF에서 마지막 프레임의 JSON 오류를 무시하고, OpenAI Chat 디코더의 `finish()`는 완료 신호 없이도 누적된 도구 호출과 `Done`을 내보냅니다. 에이전트는 이를 실제 도구 호출로 실행합니다. [client.rs:146](../crates/aether-wire/src/client.rs:146), [openai_chat.rs:191](../crates/aether-wire/src/openai_chat.rs:191), [agent.rs:108](../crates/aether-cli/src/agent.rs:108)  
   **테스트:** 완전한 `sh` 인자가 들어 있는 tool-call delta 프레임을 보낸 다음, 종료 신호 없이 `data: {`로 끝내고 EOF를 보냅니다. 파싱 오류가 반환되고 `sh`는 실행되지 않아야 합니다.

8. **SSE와 NDJSON 입력에 크기 제한이 없어 메모리를 고갈시킬 수 있습니다.**  
   SSE는 개행 없는 버퍼와 빈 줄 없는 `data:` 목록을 무제한 누적합니다. NDJSON도 `lines()`가 개행까지 전체 줄을 읽습니다. SSE의 개행 탐색은 조금씩 들어오는 긴 줄에 대해 반복해서 전체 버퍼를 훑습니다. [sse.rs:21](../crates/aether-wire/src/sse.rs:21), [rpc.rs:74](../crates/aether-cli/src/rpc.rs:74)  
   **실행 관찰:** 기존 release 바이너리가 약 8 MiB의 RPC 한 줄을 오류 없이 받아들였습니다. **추가 테스트:** 개행 없는 입력과 빈 줄 없는 `data:` 행을 각각 제한 크기 이상 전송하고, 명시적 오류와 제한된 메모리 사용을 확인합니다.

9. **경로 확인과 실제 파일 접근 사이에 symlink 교체 경합이 있습니다.**  
   `canonicalize` 후 경로 문자열을 반환하고, 호출자가 나중에 다시 파일을 열거나 임시 파일을 만듭니다. 그 사이 작업공간의 디렉터리를 외부 경로를 가리키는 symlink로 교체할 수 있으면 검사된 경계 밖에 접근할 수 있습니다. [policy.rs:64](../crates/aether-exec/src/policy.rs:64), [patch.rs:200](../crates/aether-exec/src/patch.rs:200), [patch.rs:293](../crates/aether-exec/src/patch.rs:293)  
   **테스트:** 경로 검증 직후 `workspace/subdir`을 외부 디렉터리 symlink로 교체하면서 `patch/write`를 반복합니다. 디렉터리 파일 디스크립터 기반 접근 등으로 검사와 사용을 결합해야 합니다.

10. **vault 키의 생성 권한에 짧은 노출 구간이 있습니다.**  
    임시 파일을 기본 생성 권한으로 연 다음 `chmod 0600`을 적용합니다. 기본 umask가 `022`이고 다른 로컬 사용자가 디렉터리를 통과할 수 있다면, 권한 변경 전에 열린 파일 디스크립터를 통해 이후 기록된 키를 읽을 가능성이 있습니다. 기존 키의 소유권·권한도 확인하지 않습니다. [vault.rs:168](../crates/aether-auth/src/vault.rs:168)  
    **테스트:** `umask 022`와 공유 가능한 부모 디렉터리에서 생성 중 임시 키 파일을 다른 사용자로 열어 봅니다. 생성 시점부터 `0600`과 배타적 생성을 적용해야 합니다.

## Medium

11. **loopback 콜백은 첫 연결과 첫 `read()`에 의존하며 시간 제한이 없습니다.**  
    연결만 하고 전송하지 않으면 무한 대기할 수 있고, 정상 HTTP 요청이 여러 TCP 조각으로 나뉘면 첫 조각만 파싱합니다. 콜백 경로와 메서드도 확인하지 않으며 `error`는 state 검증 전에 처리합니다. 다만 성공 코드 경로에는 state 비교가 있으므로, 이 코드만으로 성공적인 state 우회가 입증된 것은 아닙니다. [pkce.rs:93](../crates/aether-auth/src/pkce.rs:93), [pkce.rs:108](../crates/aether-auth/src/pkce.rs:108)  
    **테스트:** 연결 후 바이트를 보내지 않는 클라이언트, `GET /call`과 나머지를 나눠 보내는 클라이언트, `GET /other?code=x&state=<정상값>`, state 없는 `error=access_denied`를 각각 검사합니다.

12. **Device Flow의 만료 시간은 네트워크와 sleep에 적용되지 않습니다.**  
    deadline은 반복문 시작에서만 확인합니다. `expires_in=1, interval=3600`과 `authorization_pending` 응답은 한 시간 동안 잠들 수 있고, 응답하지 않는 토큰 서버에도 기한 없이 대기할 수 있습니다. 큰 `expires_in`의 `Instant` 덧셈도 검증하지 않습니다. [device.rs:86](../crates/aether-auth/src/device.rs:86), [device.rs:99](../crates/aether-auth/src/device.rs:99), [device.rs:119](../crates/aether-auth/src/device.rs:119), [main.rs:188](../crates/aether-cli/src/main.rs:188)  
    **테스트:** 위 1초/3600초 조합, 응답을 끝내지 않는 서버, `expires_in=18446744073709551615`를 시험합니다.

13. **손상된 vault nonce가 오류 반환 대신 panic을 일으킵니다.**  
    Base64 디코딩 결과의 길이를 검사하지 않고 `Nonce::from_slice`에 넘깁니다. 의존 라이브러리는 배열 길이가 다르면 `assert_eq!`로 panic합니다. vault 버전도 읽지만 검사하지 않습니다. 기존 vault에 키가 없으면 오류를 보고하는 대신 새 키를 만들려고 합니다. [vault.rs:70](../crates/aether-auth/src/vault.rs:70), [vault.rs:77](../crates/aether-auth/src/vault.rs:77)  
    **테스트:** 유효한 키와 함께 `{"version":1,"nonce_b64":"","ciphertext_b64":""}`를 로드하고 panic 없이 손상 오류가 반환되는지 확인합니다. 11·13바이트 nonce, 알 수 없는 version, 누락된 키도 시험합니다.

14. **429 cooldown이 전체 계정에 적용되면 다시 제한된 계정을 선택합니다.**  
    건강한 계정이 없을 때 제한 중인 전체 목록으로 되돌아갑니다. 선택 후 refresh 잠금을 기다리는 동안 cooldown이 설정돼도 재확인하지 않습니다. 또한 외부 `Retry-After`의 매우 큰 정수는 `Instant` 덧셈을 오버플로시킬 수 있습니다. [pool.rs:141](../crates/aether-auth/src/pool.rs:141), [pool.rs:155](../crates/aether-auth/src/pool.rs:155), [pool.rs:272](../crates/aether-auth/src/pool.rs:272), [client.rs:91](../crates/aether-wire/src/client.rs:91)  
    **테스트:** A·B 모두 `Retry-After: 60`을 받은 직후 다시 요청하고, 다수 호출이 같은 계정을 이미 선택한 상태에서 cooldown을 설정합니다. `Retry-After: 18446744073709551615`도 시험합니다.

15. **Seatbelt 프로필에 작업공간 경로를 안전하게 인용하지 않습니다.**  
    큰따옴표만 이스케이프하고 기존 역슬래시는 처리하지 않습니다. 예를 들어 `r#"/tmp/w\") ) (allow file-write*) ;"#` 같은 경로는 생성된 SBPL 문자열을 예상과 다르게 끝내고 규칙 형태의 내용을 주입합니다. 실제 정책 확대 여부는 이 환경에서 Seatbelt 적용이 차단되어 확인하지 못했습니다. [sandbox.rs:20](../crates/aether-exec/src/sandbox.rs:20)  
    **테스트:** 역슬래시로 끝나는 경로와 위 경로로 프로필을 생성해 실제 macOS 파서에서 컴파일하고 허용 범위를 확인합니다.

16. **긴 한 줄 파일을 읽으면 panic합니다.**  
    심볼이 없는 대형 파일의 outline에서 `tail_start`를 최소 20으로 만든 뒤 실제 줄 수를 확인하지 않고 슬라이스합니다. 병렬 배치에서는 panic한 작업 결과가 누락될 수도 있습니다. [patch.rs:103](../crates/aether-exec/src/patch.rs:103), [patch.rs:164](../crates/aether-exec/src/patch.rs:164), [executor.rs:154](../crates/aether-exec/src/executor.rs:154)  
    **테스트:** `x` 4096개로 이루어진 개행 없는 파일에 `patch {"op":"read","path":"one-line.txt"}`를 실행합니다.

17. **`hash_replace`는 범위 내부의 변경을 감지하지 못합니다.**  
    시작·끝 줄의 앞 2자리 해시만 비교합니다. 중간 줄이 바뀌어도 덮어쓸 수 있고, 한 줄 범위는 8비트 해시 충돌에도 취약합니다. [patch.rs:67](../crates/aether-exec/src/patch.rs:67), [patch.rs:250](../crates/aether-exec/src/patch.rs:250)  
    **테스트:** `first\nold\nlast\n`의 양 끝 해시를 읽은 뒤 중간을 `new`로 바꾸고 1–3행 교체를 요청합니다. 변경 충돌로 거부해야 합니다.

18. **세션 epoch와 TaskState가 재시작 후 일관되지 않습니다.**  
    epoch는 열 때마다 0으로 초기화되며 저널에 저장되지 않습니다. 실제 실행 경로에는 epoch 증가 호출도 없어 `ctx mask`가 적용 단계에 도달하지 않습니다. CLI는 기존 세션을 열 때마다 `TaskState::new`를 호출하고 상태를 저장·복원하지 않습니다. [session.rs:69](../crates/aether-core/src/session.rs:69), [session.rs:193](../crates/aether-core/src/session.rs:193), [context.rs:34](../crates/aether-core/src/context.rs:34), [main.rs:396](../crates/aether-cli/src/main.rs:396)  
    **테스트:** 노드를 mask하고 epoch를 올린 후 세션을 다시 열어 epoch와 마스킹을 비교합니다. 변경 파일·검증 결과를 기록한 TaskState도 재시작 후 비교합니다.

19. **셸 timeout이 자식 프로세스의 출력 파이프 대기까지 포함하지 않습니다.**  
    직접 실행한 셸이 먼저 종료되면 timeout 검사는 끝나지만, 파이프를 물려받은 백그라운드 프로세스가 종료될 때까지 출력 수집을 기다립니다. 훅과 외부 credential 명령 역시 별도 시간·출력 제한이 없습니다. [shell.rs:77](../crates/aether-exec/src/shell.rs:77), [shell.rs:94](../crates/aether-exec/src/shell.rs:94), [hooks.rs:62](../crates/aether-exec/src/hooks.rs:62), [pool.rs:226](../crates/aether-auth/src/pool.rs:226)  
    **테스트:** `run_shell("sleep 2 &", timeout_s=1)`이 1초 안에 종료되는지 확인합니다. 같은 셸 패턴을 별도로 실행했을 때 부모는 약 0.004초 만에 끝났지만 파이프 종료까지 약 2초가 걸렸습니다.

20. **BlobStore의 읽기와 보존량에 실질적인 제한이 없고 내용 무결성을 재검증하지 않습니다.**  
    한 줄만 요청해도 blob 전체를 읽으며, `max_lines`는 모델 스키마의 400 제한을 실행 시 강제하지 않습니다. 이미 존재하는 hash 파일은 내용 확인 없이 신뢰하고, 저장 용량 제한도 없습니다. [blob.rs:58](../crates/aether-core/src/blob.rs:58), [blob.rs:155](../crates/aether-core/src/blob.rs:155), [executor.rs:320](../crates/aether-exec/src/executor.rs:320)  
    **테스트:** 큰 blob에 `max_lines=1`과 매우 큰 `max_lines`를 요청하고 메모리·출력을 제한합니다. 저장된 `<hash>.blob` 내용을 변경한 뒤 읽기와 동일 데이터 `put`이 손상을 감지하는지도 확인합니다.

21. **RPC 세션 ID가 파일 경로에 직접 들어갑니다.**  
    RPC 클라이언트가 `session_id`를 지정할 수 있고, 이를 검증 없이 세션·영수증 경로에 결합합니다. 절대 경로나 `..`를 전달하면 지정된 저장 디렉터리 밖의 `.jsonl` 경로를 대상으로 할 수 있습니다. 영향은 RPC 호출자의 신뢰 수준과 Aether 프로세스 권한에 달립니다. [rpc.rs:165](../crates/aether-cli/src/rpc.rs:165), [rpc.rs:337](../crates/aether-cli/src/rpc.rs:337), [session.rs:69](../crates/aether-core/src/session.rs:69)  
    **테스트:** 임시 홈에서 `session_id="../../outside"`와 절대 경로를 사용해 `session/create`, `turn/run`을 호출하고 거부 여부를 확인합니다.

22. **잘못된 UTF-8 한 줄이 RPC 서버 전체를 종료합니다.**  
    잘못된 JSON은 오류 응답 후 계속 처리하지만, UTF-8 디코딩 오류는 읽기 루프 밖으로 전파됩니다. SSE 쪽은 반대로 잘못된 UTF-8을 대체 문자로 바꿔 JSON 문자열이나 도구 인자를 조용히 변경할 수 있습니다. [rpc.rs:77](../crates/aether-cli/src/rpc.rs:77), [sse.rs:36](../crates/aether-wire/src/sse.rs:36)  
    **실행 관찰:** 잘못된 JSON → 정상 `initialize` → `0xff\n` → 정상 `shutdown`을 전송했을 때 앞의 두 요청은 처리됐지만, 서버가 UTF-8 오류와 종료 코드 1을 반환해 `shutdown`은 처리하지 않았습니다.

## Low

23. **API 키를 명령행 인자로 받습니다.**  
    `auth add-key --key ...`는 키를 셸 기록이나 프로세스 인자에 노출할 수 있습니다. [main.rs:96](../crates/aether-cli/src/main.rs:96)  
    **테스트:** 실행 중 프로세스 인자에 키가 나타나는지 확인하고, stdin 등 대체 입력 경로를 제공합니다.

24. **JSON-RPC 버전과 notification 규칙을 확인하지 않습니다.**  
    `jsonrpc` 값을 읽고 사용하지 않으며, `id` 없는 요청에도 `id: null` 응답을 보냅니다. [rpc.rs:18](../crates/aether-cli/src/rpc.rs:18), [rpc.rs:99](../crates/aether-cli/src/rpc.rs:99)  
    **실행 관찰:** `"jsonrpc":"3.0"`의 `initialize`가 성공했고, `id` 없는 `initialize`에도 응답했습니다.

정상 경로에서는 PKCE verifier·state와 새 GCM nonce가 OS 난수로 생성되고, 성공 콜백의 state 비교와 같은 계정 refresh 간 잠금이 존재합니다. 다만 위 경계 사례까지 보장하지는 않습니다.

읽기 전용 환경이어서 소스나 테스트를 수정하지 않았고 전체 `cargo test`도 실행하지 않았습니다. 기존 release 바이너리로 RPC만 실행 확인했으며, loopback 소켓 바인딩과 Seatbelt 적용은 환경에서 차단되어 해당 항목은 정적 추적 결과입니다.