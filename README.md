# a11y-autopilot

접근성(AX) API만으로 데스크톱 앱을 조작하는 MCP 서버입니다. omp와 pi가 같은 바이너리를 MCP stdio 서버로 등록해서 함께 쓰도록 만들었습니다. macOS(AX)와 Linux(AT-SPI2)를 지원하고, Linux에서는 Wayland와 X11을 같은 방식으로 다룹니다.

## 목적

omp 내장 `computer` 기능은 입력 호출 하나마다 0.5초 안팎의 고정 시간이 듭니다. 그래서 계산기의 버튼을 하나씩 눌러 곱셈 10개를 계산하는 작업에 40초가 넘게 걸립니다. 이 서버는 계획 전체를 서버 안에서 실행합니다. 단계마다 모델이나 프로세스 사이를 오가지 않으므로, 같은 작업이 1초 안에 끝납니다.

- 모든 조작은 접근성 API의 action, value, text 인터페이스로만 합니다. CGEvent, XTEST, libei 같은 합성 키보드·포인터 입력은 쓰지 않습니다.
- 대상 앱이 맨 앞에 있을 필요가 없으며, 사용자의 맨 앞 앱과 포인터를 건드리지 않습니다.
- 공통 엔진(계획 실행, 조건 대기, 안전 정책, 잠금, ref 관리)과 플랫폼 백엔드 trait을 분리했습니다. 새 플랫폼은 `Backend` trait을 구현하면 추가할 수 있습니다.

## 빌드와 실행

```sh
cargo build --release          # target/release/a11y-autopilot
cargo test                     # GUI 없이 도는 테스트
cargo clippy --all-targets -- -D warnings
```

`Cargo.toml`에는 `rust-version = "1.85"`를 선언했습니다. 실제로 빌드하고 시험한 도구 모음은 macOS의 Rust 1.100과 Linux의 Rust 1.99입니다.

서버는 인자 없이 실행하면 stdin과 stdout으로 MCP(JSON-RPC 2.0, 메시지마다 한 줄)를 주고받습니다. `--version`과 `--help`, 권한을 다루는 `install`·`uninstall`·`status`만 따로 처리합니다(아래 「필요한 권한」). 로그는 stderr로만 나갑니다.

사용 순서는 다음과 같습니다.

1. `desktop_windows`로 창 id를 얻습니다. 대상 앱에 창이 하나뿐이고 `{role, name}`으로 요소를 지정할 수 있으면 이 단계를 건너뛰고 `desktop_run`에 `app`을 줍니다.
2. `desktop_observe`로 창의 접근성 트리와 `[ref=eN]` 핸들을 읽습니다. 요소 이름을 이미 알고 있으면 건너뛸 수 있습니다.
3. `desktop_run`으로 계획 전체를 한 번에 실행하고, 실패한 항목만 돌려받습니다. 창은 `window`(창 id) 또는 `app`(앱 이름) 중 하나로 지정합니다. 결과의 `window`에는 실행한 창 id가 들어 있어서 이후 `desktop_observe`에 그대로 쓸 수 있습니다.

## 도구 계약

### `desktop_windows {app?}`

실행 중인 앱의 최상위 창을 나열합니다.

| 인자 | 설명 |
| --- | --- |
| `app` | 앱 이름, 번들 ID 또는 프로세스 이름입니다. 대소문자를 구분하지 않으며, 정확히 일치하는 앱이 있으면 그 앱만 고르고 없으면 이름에 포함된 앱을 고릅니다. macOS에서는 지역화된 이름(`계산기`), 번들 ID(`com.apple.calculator`), 프로세스 이름(`Calculator`)이 모두 맞습니다. |

결과 예시입니다.

```json
{"windows":[{"app":"계산기","appId":"com.apple.calculator","id":"w1","pid":19539,"title":"계산기"}]}
```

창 id(`w1`)는 서버가 살아 있는 동안 같은 창에 계속 붙어 있습니다. 서버 인스턴스마다 id가 따로 부여되므로, omp와 pi가 각자 띄운 서버의 id를 서로 바꿔 쓸 수 없습니다. 안전 정책이 거절하는 앱은 목록에서 빼고 `hiddenApps`에 개수만 적습니다. 읽지 못한 앱이 있으면 `warnings`에 이유를 적고, 5개를 넘으면 나머지 개수만 한 줄로 적습니다.

### `desktop_observe {window, maxDepth?, diff?}`

창의 접근성 트리를 한 줄에 노드 하나씩 텍스트로 돌려줍니다.

```
window w1 "계산기" · app 계산기 (com.apple.calculator) · pid 19539 · 34 nodes
- window "계산기" [ref=e1] actions=raise
  - group [ref=e2]
    - splitgroup [ref=e7]
      - group [ref=e11] (focused)
        - group [ref=e12] (focused)
          - scrollarea [ref=e13] actions=scrollleftbypage,scrollrightbypage,scrollupbypage,scrolldownbypage,복사
            - statictext "필드 편집" [ref=e34]: "0"
          - button "7" [ref=e18] actions=press
          - button "곱하기" [ref=e21] actions=press
          - button "등호" [ref=e33] actions=press
```

한 줄의 형식은 `- 역할 "이름" [ref=eN]: "값" (상태) actions=동작,동작`입니다.

- 역할은 플랫폼 역할 이름을 소문자 어휘로 통일한 값입니다(`button`, `checkbox`, `textfield`, `statictext`, `window` 등). AT-SPI의 `push button`은 `button`으로, `label`은 `statictext`로 바뀝니다.
- 이름은 title이고, title이 없으면 description입니다(macOS). Linux는 AT-SPI의 Name입니다.
- 상태는 `(checked)`, `(mixed)`, `(selected)`, `(disabled)`, `(focused)`입니다.
- ref는 같은 요소를 여러 번 읽어도 유지됩니다. 요소의 역할이나 이름이 바뀌면 새 ref가 발급되고, 이전 ref는 읽었을 때의 정체성을 그대로 기억합니다.
- 노드는 800개까지 읽고, 잘렸으면 마지막 줄에 표시합니다. 폭이 넓은 층부터 읽으므로 깊은 층이 먼저 잘립니다. 읽는 시간은 20초로 제한합니다. `maxDepth`는 창을 0층으로 셉니다.
- `diff: true`이면 같은 창을 직전에 읽은 결과와 비교해서 추가된 줄(`+`), 사라진 줄(`-`), 바뀐 줄(`~`)만 돌려줍니다. 직전 결과가 없으면 전체 트리를 돌려줍니다.
- 비밀번호 필드(`securetextfield`)의 값은 읽지도 돌려주지도 않습니다. 값이 200자를 넘으면 앞부분만 싣고 남은 글자 수를 적습니다.

### `desktop_run {window | app, items, settleMs?, stopOnMismatch?}`

계획 전체를 서버 안에서 실행합니다. 창은 `window`와 `app` 중 정확히 하나로 지정합니다. 둘 다 주거나 둘 다 생략하면 아무것도 실행하지 않고 `invalid_arguments`를 돌려줍니다.

```json
{
  "window": "w1",
  "settleMs": 1000,
  "items": [
    {
      "id": "137x4",
      "steps": [
        {"op": "press", "target": {"role": "button", "name": "1"}},
        {"op": "press", "target": {"role": "button", "name": "3"}},
        {"op": "press", "target": {"role": "button", "name": "7"}},
        {"op": "press", "target": {"role": "button", "name": "곱하기"}},
        {"op": "press", "target": {"role": "button", "name": "4"}},
        {"op": "press", "target": {"role": "button", "name": "등호"}}
      ],
      "expect": {"target": {"role": "statictext", "name": "필드 편집"}, "equals": "548"}
    }
  ]
}
```

버튼 이름은 한국어 macOS 계산기의 이름입니다. 요소의 이름은 앱의 표시 언어를 따르므로, 먼저 `desktop_observe`로 어떤 이름이 있는지 확인합니다.

| 인자 | 설명 |
| --- | --- |
| `window` | `desktop_windows`가 돌려준 창 id입니다(예: `w1`). |
| `app` | 앱 이름, 번들 ID 또는 프로세스 이름입니다. 일치 규칙은 `desktop_windows`의 `app`과 같고, 그 앱의 창에서 바로 실행하므로 `desktop_windows`를 먼저 부를 필요가 없습니다. 창 id는 `desktop_windows`가 돌려주는 것과 같은 값으로 등록됩니다. 안전 정책이 거절하는 앱은 고를 수 없습니다(`forbidden_app`). |
| `items[].id` | 실패 보고에 그대로 돌려줍니다. 생략하면 항목의 순번입니다. |
| `items[].steps` | 순서대로 실행할 단계입니다. 아래 표를 참고하세요. |
| `items[].expect` | 단계를 모두 마친 뒤 확인할 조건입니다. |
| `settleMs` | `expect`가 참이 될 때까지 기다리는 최대 시간입니다. 기본값은 1000 ms이고, 10 ms 간격으로 다시 읽습니다. |
| `stopOnMismatch` | `true`이면 처음 실패한 항목에서 멈춥니다. 기본값은 `false`입니다. |

단계의 `op`는 다음과 같습니다.

| op | 필드 | 동작 |
| --- | --- | --- |
| `press` | `target` | 기본 동작을 보냅니다(`AXPress`, AT-SPI의 0번 action). |
| `perform` | `target`, `action` | 이름으로 고른 동작을 보냅니다. `AX` 접두어는 생략할 수 있습니다. |
| `setValue` | `target`, `value` | 값을 설정합니다. 문자열, 숫자, 불리언을 받으며 체크박스는 불리언으로 맞춥니다. |
| `insertText` | `target`, `text` | 편집 가능한 텍스트 요소의 끝에 글자를 덧붙입니다. 바꾸려면 `setValue`를 씁니다. |
| `focus` | `target` | 요소에 포커스를 줍니다. |
| `wait` | `ms` 또는 `until`, `timeoutMs` | `ms`만큼 멈추거나, `until`(아래 `expect`와 같은 형식)이 참이 될 때까지 기다립니다. 한 번에 60초까지 쓸 수 있습니다. |

대상(`target`)은 `{"ref": "e12"}` 또는 `{"role": "button", "name": "7"}`로 지정합니다. 이름은 정확히 일치해야 하며, 여러 요소가 맞으면 `ambiguous` 오류입니다. `role`만 쓰거나 `name`만 쓸 수도 있습니다. 편의상 `"target": "e12"`나 단계에 `ref`/`role`/`name`을 직접 쓰는 형태도 받습니다. `{role, name}` 대상은 실행을 시작한 뒤 처음 쓸 때 창을 한 번만 훑어서 찾고, 찾지 못하면 한 번 더 훑습니다. Linux의 GTK 3 앱에서는 앞선 호출에서 읽은 요소 목록을 다시 써서 창을 훑지 않습니다(아래 「Linux」 참고).

`expect`는 `target`과 다음 중 하나로 이루어집니다.

| 조건 | 의미 |
| --- | --- |
| `equals` (별칭 `value`) | 요소의 값이 이 글자와 정확히 같아야 합니다. |
| `pattern` | 요소의 값이 이 정규식에 맞아야 합니다(앵커가 없으면 일부만 맞아도 됩니다). |
| `state` | `checked`, `unchecked`, `selected`, `unselected`, `enabled`, `disabled`, `focused`, `unfocused` 중 하나입니다. |

결과는 실패한 항목만 담습니다.

```json
{"window": "w1", "done": 9, "total": 10, "ms": 512,
 "failures": [{"id": "137x4", "reason": "expect_mismatch", "expected": "548", "actual": "547"}]}
```

`window`는 실행한 창 id이며 `window`로 지정했든 `app`으로 지정했든 항상 들어 있습니다. `done`은 단계를 모두 실행했고 조건도 참이었던 항목의 수입니다. 실패 항목은 항상 `id`와 `reason`을 담고, 단계에서 실패했으면 `step`(0부터 센 단계 번호)과 `op`를, 조건이 맞지 않았으면 `expected`와 `actual`을, 설명이 필요하면 `detail`을 더합니다. 중간에 멈추면 아직 실행하지 않은 항목의 수가 `notRun`에 나옵니다.

| 실패 사유 | 의미 |
| --- | --- |
| `stale_ref` | 동작 직전에 읽은 역할이나 이름이 ref를 읽었을 때와 달라졌거나, 요소가 사라졌습니다. 아무것도 보내지 않습니다. |
| `not_found`, `ambiguous` | `{role, name}`에 맞는 요소가 없거나 둘 이상입니다. |
| `unknown_ref`, `wrong_window` | 모르는 ref이거나 다른 창에서 읽은 ref입니다. |
| `disabled` | 비활성 요소입니다. 누르지 않습니다. |
| `secure_field` | 비밀번호 필드입니다. 값을 읽지도 쓰지도 않습니다. |
| `action_unsupported` | 요소가 그 동작을 지원하지 않습니다. 가능한 동작을 `detail`에 적습니다. |
| `expect_mismatch`, `wait_timeout` | `settleMs`(또는 `timeoutMs`) 안에 조건이 참이 되지 않았습니다. 마지막으로 읽은 값이 `actual`입니다. |
| `app_busy`, `backend_error`, `permission_denied` | 앱이 응답하지 않았거나 접근성 호출이 실패했거나 권한이 없습니다. |

`app`으로 창을 고르지 못하면 아무것도 실행하지 않고 도구 오류를 돌려줍니다.

| 오류 | 의미 |
| --- | --- |
| `invalid_arguments` | `window`와 `app`을 둘 다 주었거나 둘 다 생략했습니다. 빈 문자열도 거절합니다. |
| `no_window` | `app`에 맞는 창이 없습니다. 예: `no window found for app 'Calc'`. |
| `ambiguous_window` | `app`에 맞는 창이 둘 이상입니다. 메시지에 후보 창의 id와 제목이 들어 있으므로, 그 id를 `window`로 주고 다시 호출합니다. 예: `app 'Calculator' matches 2 windows: w1 "Calculator" (Calculator), w3 "Scientific" (Calculator); nothing was run, call again with window set to one of these ids`. |
| `forbidden_app` | `app`이 안전 정책이 거절하는 앱입니다. |

실행이 중간에 멈추면 결과에 `stopped`가 붙고 도구 결과가 오류(`isError`)로 표시됩니다.

| `stopped.reason` | 의미 |
| --- | --- |
| `cancelled` | 클라이언트가 `notifications/cancelled`를 보냈습니다. 다음 단계를 보내기 전에 멈춥니다. 취소된 요청에는 MCP 규약대로 응답하지 않습니다. |
| `user_intervened` | macOS에서 대상 앱이 맨 앞에 있는 동안 사용자가 키를 누르거나 클릭했습니다. |
| `user_abort` | macOS에서 Esc를 1초 안에 두 번 눌렀습니다. 어느 앱에서든 멈춥니다. |
| `input_busy` | 다른 프로세스가 입력 잠금을 5초 넘게 쥐고 있어서 아무것도 실행하지 않았습니다. |

입력 감시를 만들 수 없으면(권한 없음) 실행은 하되 결과의 `warnings`에 이유를 적습니다.

### `desktop_screenshot {window}`

창의 PNG 이미지를 돌려줍니다.

- macOS는 그 창 하나만 캡처합니다. 창이 뒤에 있어도 됩니다. 1배율(포인트당 픽셀 1개)로 캡처해서 이미지를 작게 유지합니다.
- Linux는 xdg-desktop-portal의 Screenshot 인터페이스를 비대화형으로 호출합니다. 호출하기 전에 이 서버의 앱 ID를 포털에 등록하며, 데스크톱이 그 앱 ID의 스크린샷을 이미 허용해야 합니다(`a11y-autopilot install`로 한 번 등록합니다. 아래 「필요한 권한」). 포털이 거절하면 이유를 담은 오류를 돌려주고, 15초 안에 응답하지 않으면 요청을 취소하고 오류를 돌려줍니다. 응답하지 않는 포털에서는 요청 취소를 기다리는 시간까지 합쳐 약 17초가 걸립니다. 확인 창이 원인일 수 있는 상태(앱 ID가 등록되지 않았거나 저장된 권한이 없는 상태)이면 그 오류에 `install`을 안내하는 문장이 붙습니다. Wayland에서는 창을 잘라낼 수 없어서 전체 화면을 돌려주고 그 사실을 글로 덧붙입니다. X11에서는 AT-SPI가 알려 주는 창 좌표로 잘라냅니다.

## 안전 장치

- **ref 신원 확인**: 동작 직전에 요소의 역할과 이름을 다시 읽어서 ref를 읽었을 때와 비교합니다. 다르면 그 항목을 `stale_ref`로 실패 처리하고 동작을 보내지 않습니다. 비활성 요소는 누르지 않습니다. `{role, name}` 대상은 이름으로 찾는 것이므로, 이름이 바뀌었을 때 창을 다시 훑어서 새 이름의 요소를 찾습니다.
- **금지 앱**: 비밀번호 관리자와 시스템 보안 프로세스(Passwords, 1Password, Bitwarden, KeePassXC, Keychain Access, SecurityAgent, polkit·kwallet·pinentry 대화창 등)는 관찰과 조작을 모두 거절합니다. 창 목록에서 빼고, 이름으로 직접 지정하면 `forbidden_app` 오류를 돌려줍니다. 앱은 번들 ID, 프로세스 이름, 표시 이름으로 판정합니다.
- **비밀번호 필드**: 필드의 역할이 `securetextfield`이면 값을 읽지 않습니다. macOS는 subrole을 확인한 뒤에만 값을 요청하고, 백엔드가 값을 돌려주더라도 엔진이 버립니다. 이런 필드에는 `setValue`와 `insertText`도 보내지 않습니다.
- **사용자 개입 감지(macOS)**: `desktop_run`이 도는 동안에만 listen-only CGEventTap으로 키 입력과 클릭을 셉니다. 이벤트를 막거나 바꾸지 않습니다. 대상 앱이 맨 앞에 있는 상태에서 입력이 들어오면 남은 단계를 멈추고 `user_intervened`를 돌려줍니다. Esc를 1초 안에 두 번 누르면 어느 앱에서든 `user_abort`로 멈춥니다. 탭은 실행이 시작될 때 만들고 끝날 때 없앱니다.
- **프로세스 간 입력 잠금**: `desktop_run`은 `~/.cache/a11y-autopilot/input.lock`에 `flock`을 걸고 실행합니다. 최대 5초 기다려도 잠그지 못하면 `input_busy`로 멈춥니다. omp와 pi가 각자 띄운 서버가 같은 화면에서 동시에 조작하지 못하게 하는 장치입니다. `A11Y_AUTOPILOT_LOCK_FILE`로 경로를 바꿀 수 있습니다.
- **Linux의 중단 수단**: Wayland는 전역 키 감시를 허용하지 않으므로 사용자 개입 감지가 없습니다. 실행 중인 계획은 MCP 취소로만 멈출 수 있습니다.

## MCP 클라이언트에 등록하기

아래는 설정 예시이며, 이 저장소의 작업으로 설정 파일을 고치지는 않았습니다.

omp는 `~/.omp/agent/mcp.json`의 `mcpServers`에 등록합니다(기존 항목과 같은 형식입니다).

```json
{
  "mcpServers": {
    "a11y-autopilot": {
      "type": "stdio",
      "command": "/절대/경로/a11y-autopilot",
      "args": []
    }
  }
}
```

pi는 MCP 클라이언트를 내장하지 않으므로 MCP 어댑터 확장이 필요합니다. 어댑터가 읽는 설정 파일의 위치와 키 이름은 어댑터마다 다를 수 있어서 이 저장소에서는 확인하지 않았습니다. 일반적인 `mcpServers` 형식은 위 예시와 같습니다.

Linux에서 `desktop_screenshot`을 쓰려면 등록한 바이너리로 `a11y-autopilot install`을 한 번 실행합니다(아래 「필요한 권한」).

## 필요한 권한

권한은 서버를 띄운 앱(터미널이나 omp를 실행한 앱)에 부여합니다.

| 플랫폼 | 권한 | 용도 |
| --- | --- | --- |
| macOS | 손쉬운 사용(Accessibility) | 필수입니다. 없으면 모든 호출이 `permission_denied`입니다. |
| macOS | 화면 및 시스템 오디오 녹화 | `desktop_screenshot`에 필요합니다. |
| macOS | 입력 모니터링 | 사용자 개입 감지에 필요합니다. 없으면 감지 없이 실행하고 결과에 경고를 넣습니다. |
| Linux | 세션 D-Bus와 AT-SPI 버스 접근 | 데스크톱 세션 안에서 실행해야 합니다. `DBUS_SESSION_BUS_ADDRESS`와 `XDG_RUNTIME_DIR`가 필요합니다. |
| Linux | 포털 스크린샷 허용 | `desktop_screenshot`에 필요합니다. `a11y-autopilot install`로 한 번 등록합니다(아래). |

### Linux: `install`로 스크린샷 권한을 등록합니다

서버를 MCP 클라이언트에 등록한 뒤 Linux에서는 한 번 `install`을 실행합니다. 데스크톱 세션 안에서(`DBUS_SESSION_BUS_ADDRESS`가 있는 셸에서) 실행해야 합니다.

```sh
a11y-autopilot install     # 등록합니다. 다시 실행해도 결과가 같습니다.
a11y-autopilot status      # 등록 상태와 저장된 권한 값을 보여 줍니다. 빠진 것이 있으면 종료 코드가 1입니다.
a11y-autopilot uninstall   # install이 만든 것을 모두 지웁니다. 이미 없어도 오류가 아닙니다.
```

`install`은 두 가지를 만듭니다.

- 데스크톱 항목 `~/.local/share/applications/io.github.zerodice0.A11yAutopilot.desktop`입니다. `$XDG_DATA_HOME`이 있으면 그 아래 `applications`에 만듭니다. 사용자에게 보이지 않는 항목(`NoDisplay=true`)이며, `Exec`는 `install`을 실행한 파일의 절대 경로입니다.
- 포털 권한 저장소(`org.freedesktop.impl.portal.PermissionStore`)의 `screenshot` 표 안 `screenshot` 항목에, 앱 ID `io.github.zerodice0.A11yAutopilot`의 값 `yes`입니다.

서버는 스크린샷을 요청하기 전에 같은 D-Bus 연결에서 `org.freedesktop.host.portal.Registry.Register`로 이 앱 ID를 포털에 밝힙니다. 포털은 앱 ID와 같은 이름의 데스크톱 항목을 찾고, 그 항목의 `Exec` 프로그램이 있어야 등록을 받아 줍니다. 등록된 앱 ID의 권한은 권한 저장소에서 찾습니다. `install`이 끝나면 포털에 직접 등록해 보고 결과를 보여 줍니다.

**왜 필요한가**: 앱 ID를 밝히지 않은 프로세스는 포털에게 신원 불명의 프로그램입니다. 이런 프로그램이 비대화형으로 스크린샷을 요청하면 최신 xdg-desktop-portal은 사용자에게 접근 확인 창을 띄우도록 데스크톱 백엔드에 요청합니다. MCP 클라이언트가 서버를 부릴 때는 그 창에 답하는 사람이 없어서 15초 시간 제한에 걸립니다. 확인 창이 열려 있는 동안에는 포털이 다른 호출에도 답하지 않으므로, 한 번의 시도가 포털을 멈추게 만들기도 합니다. 그렇다고 빈 앱 ID(앱 ID를 밝히지 않은 요청)에 권한을 줄 수는 없습니다. 그 권한은 앱 ID를 밝히지 않는 모든 프로그램에 열리기 때문입니다. 그래서 서버에 고정 앱 ID를 주고, 그 ID에만 권한을 기록합니다.

- 서버 파일을 옮기거나 지웠다면 새 위치에서 `install`을 다시 실행합니다. 데스크톱 항목의 `Exec` 프로그램이 없으면 포털이 등록을 거절하고, 그러면 확인 창이 다시 뜹니다. `status`는 포털이 거절한 이유를 그대로 보여 줍니다.
- 포털에 `Registry` 인터페이스가 없는 오래된 xdg-desktop-portal에서는 서버가 등록을 건너뛰고 예전처럼 요청합니다. 이때 `install`은 아무 효과가 없으며, `status`는 그 사실을 알려 줍니다.
- 확인 창이 열려 있는 동안 포털이 멈춰 있으면 `install`의 포털 확인도 5초 뒤에 답을 얻지 못하고 종료 코드 1로 끝납니다. 창에 답하거나 `systemctl --user restart xdg-desktop-portal`로 포털을 다시 시작한 뒤 `status`로 확인합니다.

### macOS: `status`로 물려받은 권한을 확인합니다

macOS의 권한은 서버를 띄운 앱(터미널 등)에 속하고, 사용자가 시스템 설정에서만 줄 수 있습니다. 그래서 `install`과 `status`는 같은 일을 합니다. 이 프로세스가 물려받은 권한(손쉬운 사용, 화면 및 시스템 오디오 녹화, 입력 모니터링)을 확인해서 보여 주고, 없는 권한은 시스템 설정에서 어느 앱에 줘야 하는지 안내합니다. 권한을 요청하는 창은 띄우지 않으며, 하나라도 없으면 종료 코드가 1입니다. `uninstall`은 지울 것이 없습니다.

## 플랫폼별 차이와 한계

### macOS

- 창 id는 서버가 부여하며, 지역화된 앱 이름과 번들 ID로 앱을 찾습니다.
- Electron과 Chromium 계열 앱은 접근성 트리를 비워 두는 경우가 있습니다. 이 서버는 그런 앱의 접근성을 대신 켜지 않습니다.
- 키 입력은 Secure Event Input이 켜져 있는 동안(비밀번호 필드에 포커스가 있거나 터미널의 보안 키보드 입력을 쓸 때) 이벤트 탭에 전달되지 않습니다. 이 구간의 키 입력은 감지하지 못합니다.
- `AXPress`는 앱 안에서 처리되는 시간만큼 걸립니다. AppKit 체크박스는 한 번에 약 100 ms가 듭니다.
- 요소의 이름은 `AXTitle`이고, 비어 있으면 `AXDescription`입니다. 둘 다 비어 있는 요소는 이름이 없으므로 `role`만으로 찾거나 ref로 지정해야 합니다.

### Linux

- Wayland에서는 전역 입력 감시가 불가능해서 사용자 개입 감지가 없습니다. 중단 수단은 MCP 취소뿐입니다. X11에서도 현재는 같습니다.
- Qt와 Chromium 앱은 접근성이 꺼져 있으면 트리를 내놓지 않습니다. 다음 중 하나로 켭니다.
  - 세션 전체: `busctl --user set-property org.a11y.Bus /org/a11y/bus org.a11y.Status IsEnabled b true`(GNOME은 `gsettings set org.gnome.desktop.interface toolkit-accessibility true`)
  - Qt 앱: 환경 변수 `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`을 주고 앱을 다시 실행합니다.
  - Chromium과 Electron 앱: `--force-renderer-accessibility` 옵션으로 실행합니다.
- 동작 이름은 툴킷이 번역한 이름이 아니라 번역하지 않은 이름(`click`, `activate` 등)으로 보여 줍니다. `perform`은 두 이름을 모두 받습니다.
- 값은 Text 인터페이스(없으면 Value 인터페이스)에서 읽고, 4096자까지만 읽습니다.
- GTK 3 창은 툴킷의 접근성 캐시를 한 번에 요청해 읽습니다. 캐시 내용이 서로 맞지 않거나 창에 `GtkListBox`, `GtkTreeView`처럼 캐시에 자식이 없는 위젯이 있으면 요소를 묶음으로 나눠 읽습니다. Qt, Chromium, GTK 4 앱도 묶음으로 읽습니다.
- GTK 3 앱에서는 `desktop_run`이 `{role, name}` 대상을 찾을 때 쓰는 요소 목록을 호출 사이에 유지합니다. 앱이 보내는 변경 이벤트를 반영하고, 이벤트 없이 추가되는 요소가 있어서 실행마다 한 번 자식 수를 실제 창과 비교합니다. 이 목록은 후보를 찾는 데만 씁니다. 동작 직전의 역할·이름 확인과 `expect`는 항상 실제 창을 읽고, 찾지 못하거나 여럿이 맞으면 창을 새로 읽은 뒤 판정합니다. `desktop_observe`는 `diff`를 포함해 항상 실제 창을 읽습니다.
- 위 방식의 한계로, 버튼 안쪽의 라벨 위젯만 바뀌어 버튼 이름이 달라지면 GTK 3가 이벤트를 보내지 않습니다. 이 때문에 이름이 같아진 버튼이 새로 생겨도 `ambiguous`가 되지 않고, 원래 그 이름이던 버튼에 동작을 보낼 수 있습니다. `desktop_observe`를 호출하면 목록이 새로 만들어집니다.
- `insertText`는 툴킷마다 캐럿 위치가 달라서(GTK는 값을 설정한 뒤에도 0을 보고합니다) 항상 끝에 덧붙입니다. macOS도 같은 규칙을 씁니다.
- 스크린샷은 xdg-desktop-portal에 의존합니다. 개발에 쓴 CachyOS KDE Plasma(Wayland) 환경의 첫 시도에서는 38일 동안 떠 있던 KDE 포털 백엔드가 그 사이 패키지 업그레이드로 바이너리가 교체된 상태에서 QML을 불러오다 SEGV로 종료했습니다. 두 포털 서비스를 재시작한 뒤의 시도에서는 포털이 비대화형 Screenshot 요청에 응답하지 않았습니다. 원인은 서버가 앱 ID를 밝히지 않아 포털이 접근 확인 창을 요청한 것이었고, 서버가 앱 ID를 등록하고 `install`로 권한을 기록하도록 바꾸었습니다. 이 방식은 CachyOS(xdg-desktop-portal 1.22.1, xdg-desktop-portal-kde 6.8.3)에 격리한 KDE Wayland 세션(가상 kwin)을 만들어 시험했습니다. `install` 전에는 위 시도와 같이 15초 시간 제한에 걸렸고(요청 취소까지 17초), 그 오류는 `install`을 안내했습니다. `install` 뒤에는 확인 창 없이 약 0.1초 만에 전체 화면 PNG(1280×800)가 돌아왔고, `uninstall`하면 다시 시간 제한에 걸렸습니다. KDE 포털 백엔드는 스크린샷 파일을 `~/Pictures`에 저장하며, 이 시험에서는 그 폴더가 없을 때 요청이 실패했습니다. 포털이 멈췄다면 `systemctl --user restart xdg-desktop-portal`로 복구할 수 있습니다.

## 측정 결과

릴리스 빌드로 5회씩 실행했고, 값은 서버가 보고한 `ms`입니다(MCP 왕복 시간은 1~2 ms 더 깁니다). 모든 실행에서 실패는 0건이었습니다.

| 검증 | 플랫폼 | 항목 | 실패 | 서버 시간(중앙값, 범위) |
| --- | --- | --- | --- | --- |
| 계산기 곱셈 10개(버튼마다 `press` 하나, 표시값 확인) | macOS | 10/10 | 0 | 458 ms (422~506 ms) |
| 체크박스 20개 중 홀수 10개 켜기(AppKit) | macOS | 10/10 | 0 | 1003 ms (992~1102 ms) |
| 체크박스 20개 중 홀수 10개 켜기(GTK3, KDE Wayland) | Linux | 10/10 | 0 | 21 ms (20~21 ms) |

요소가 630개인 GTK 3 창(목록 600행)에서 `8a62e46`과 비교한 결과입니다. 격리한 KDE Wayland 세션에서 10회씩 번갈아 실행했고, 값은 MCP 왕복 시간의 중앙값입니다. 다른 작업이 함께 돌던 장비(1분 평균 부하 9~14)에서 쟀으므로 절대값보다 배율을 참고합니다.

| 호출 | 이전 | 이후 | 배율 |
| --- | ---: | ---: | ---: |
| `desktop_run` 이름으로 `press`(창 id, 두 번째 호출부터) | 307.3 ms | 1.8 ms | 173배 |
| `desktop_run` 이름으로 `press`(앱 이름, 두 번째 호출부터) | 315.4 ms | 1.8 ms | 174배 |
| `desktop_run` `expect`만 확인 | 299.3 ms | 1.2 ms | 259배 |
| `desktop_run` 서로 다른 이름 20개 `press` | 324.2 ms | 11.9 ms | 27배 |
| `desktop_run` 이름으로 `press`(서버를 켠 뒤 첫 호출) | 320.5 ms | 20.0 ms | 16배 |
| `desktop_run` 없는 이름(`not_found`) | 348.8 ms | 19.3 ms | 18배 |
| `desktop_observe` | 403.6 ms | 19.3 ms | 21배 |
| `desktop_observe`(`diff`) | 480.0 ms | 19.1 ms | 25배 |
| `desktop_run` ref로 `press` | 2.2 ms | 1.3 ms | 1.6배 |

- 창 전체를 읽는 호출의 시간은 대부분 GTK가 요소 630개의 상태를 계산하는 시간입니다. 이름으로 여러 번 누르는 호출은 누를 때마다 확인과 동작에 왕복이 한 번씩 필요합니다.
- macOS 체크박스 시간은 서버 오버헤드가 아니라 앱의 처리 시간입니다. Swift로 `AXUIElementPerformAction`을 직접 호출해도 체크박스 한 번에 약 100 ms가 걸렸습니다.
- 사용자의 맨 앞 앱은 모든 macOS 실행에서 바뀌지 않았습니다.
- 비교용 참고 수치입니다(이 서버가 아니라 과제 배경에서 따로 측정한 값입니다). omp `computer`로 같은 계산기 작업을 하면 41.7초이고, macOS AX를 직접 호출하면 0.46~0.53초입니다.
- 사용자 개입 감지는 합성 키 입력으로 확인했습니다. 다른 앱이 맨 앞일 때의 입력은 무시하고, 대상 앱이 맨 앞일 때의 입력은 `user_intervened`로, Esc 두 번은 `user_abort`로 멈췄습니다.

## 검증 방법

기본 `cargo test`는 GUI 없이 가짜 백엔드로 엔진을 검증합니다. 기대값 불일치, `stale_ref`, 취소, 입력 잠금 대기, 금지 앱, 비밀번호 필드, ref 유지, diff, 프로토콜 처리를 다룹니다. 실제 데스크톱이 필요한 검증은 기본 실행에서 빠져 있습니다.

```sh
cargo test -- --ignored                       # 실제 백엔드에 창 목록을 요청하는 스모크 테스트
scripts/verify_live.py                        # 기본: macOS는 calculator, checkboxes, extras, Linux는 checkboxes, extras
scripts/verify_live.py --scenario calculator  # macOS: 계산기 곱셈 10개
scripts/verify_live.py --scenario checkboxes  # 체크박스 앱(AppKit/GTK3) 홀수 10개
scripts/verify_live.py --scenario extras      # setValue, insertText, focus, 비밀번호 필드, diff, 스크린샷
scripts/verify_live.py --scenario guard       # macOS: 사용자 개입 감지(합성 키 입력)

# Linux: 화면에 창을 띄우지 않는 격리 세션에서 실행
scripts/isolated_session.sh /usr/bin/python3 scripts/verify_tracking.py --binary target/release/a11y-autopilot
scripts/isolated_session.sh /usr/bin/python3 scripts/benchmark_linux.py --baseline <이전 바이너리> --candidate target/release/a11y-autopilot
```

- 실제 검증은 모두 서버를 stdio로 실행하는 MCP 클라이언트(`scripts/mcp_client.py`)를 통해 진행합니다. 시험 앱은 검증이 끝나면 종료합니다.
- `verify_tracking.py`는 GTK 3 시험 앱을 무작위로 바꾸면서(추가, 삭제, 이동, 이름 변경 등) `diff`가 실제 창과 같은지, 이름으로 찾은 결과(`not_found`, `ambiguous` 포함)가 맞는지 확인합니다. `--seed`로 재현하고, `--no-listbox`로 캐시를 한 번에 읽는 경로를 시험합니다.
- `guard` 시나리오는 계산기와 시험 앱을 잠깐 맨 앞으로 가져온 뒤 원래 앱을 복원하므로 기본 실행에 포함하지 않습니다.
- Linux에서는 시스템 python3(`/usr/bin/python3`, python-gobject와 GTK 3 필요)로 시험 앱을 띄우고 세션 환경 변수를 넘겨야 합니다. 스크린샷 확인을 빼려면 `--no-screenshot`을 씁니다. 스크린샷 확인까지 통과하려면 시험에 쓰는 바이너리로 먼저 `install`을 실행합니다. 하지 않으면 확인 창 때문에 포털 오류가 나며, 스크립트는 이를 문서화된 동작으로 처리합니다.
- 임시 서버 하나로 호출해 보려면 `scripts/mcp_client.py windows '{"app":"Calculator"}'`처럼 실행합니다.

## 저장소 구조

```
src/
  main.rs                 진입점(--version, --help, stdio 서버)
  lib.rs
  mcp.rs                  MCP stdio: JSON-RPC, 취소 알림, 종료 처리
  tools.rs                도구 정의(스키마)와 인자 검사, 결과 포장
  cancel.rs               취소 토큰
  lock.rs                 프로세스 간 입력 잠금(flock)
  roles.rs                역할 어휘 통일
  safety.rs               금지 앱 정책
  engine/                 플랫폼과 무관한 엔진
    mod.rs                창 등록, 관찰, diff
    plan.rs               계획 모델과 파서(오류에 경로를 적음)
    run.rs                계획 실행, 대상 해석, 신원 확인, 조건 대기
    refs.rs               ref 표
    tracked.rs            호출 사이에 유지하는 요소 목록(대상 후보 찾기)
    tree.rs               트리 수집과 텍스트 출력
    tests.rs              가짜 백엔드로 하는 엔진 테스트
  backend/
    mod.rs                Backend trait과 공통 타입
    fake.rs               테스트용 메모리 백엔드
    macos/                AX FFI, 앱 탐색, 입력 감시(이벤트 탭), 창 캡처
    linux/                AT-SPI D-Bus 클라이언트, xdg-desktop-portal 스크린샷과 앱 ID 등록, 포털 권한 저장소 클라이언트
  setup/                  install, uninstall, status 명령(Linux: 데스크톱 항목과 권한 저장, macOS: 권한 확인)
tests/
  stdio.rs                실제 바이너리를 stdio로 띄우는 테스트
  fixtures/               시험 앱(AppKit, GTK3)과 합성 키 입력 도구
scripts/
  mcp_client.py           최소 MCP 클라이언트
  verify_live.py          실제 데스크톱 검증
  verify_tracking.py      무작위 변경과 실제 창 대조(Linux)
  benchmark_linux.py      두 바이너리의 속도 비교(Linux)
  isolated_session.sh     가상 KWin과 별도 버스로 명령 실행(Linux)
```

## 라이선스

MIT 라이선스입니다. 전문은 [LICENSE](LICENSE)에 있습니다.
