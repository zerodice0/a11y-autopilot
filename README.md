# a11y-autopilot

접근성(AX) API로 데스크톱 앱을 조작하는 MCP 서버입니다. 접근성으로 되지 않는 조작에 한해, 계획이 명시한 단계에서만 실제 키보드·마우스 입력을 보냅니다(「점유」). omp와 pi가 같은 바이너리를 MCP stdio 서버로 등록해서 함께 쓰도록 만들었습니다. macOS(AX)와 Linux(AT-SPI2)를 지원하고, Linux에서는 Wayland와 X11을 같은 방식으로 다룹니다. 합성 입력은 macOS와 Linux X11에서만 보냅니다.

## 목적

omp 내장 `computer` 기능은 입력 호출 하나마다 0.5초 안팎의 고정 시간이 듭니다. 그래서 계산기의 버튼을 하나씩 눌러 곱셈 10개를 계산하는 작업에 40초가 넘게 걸립니다. 이 서버는 계획 전체를 서버 안에서 실행합니다. 단계마다 모델이나 프로세스 사이를 오가지 않으므로, 같은 작업이 1초 안에 끝납니다.

- 기본 조작은 접근성 API의 action, value, text 인터페이스로만 합니다. 합성 키보드·포인터 입력(macOS의 CGEvent, Linux X11의 XTest)은 계획의 `click`, `key`, `type` 단계가 `takeover: true`로 요청할 때만 보냅니다. 이 입력은 사용자의 포인터와 키보드를 점유하므로 모든 화면 위쪽에 배너를 띄웁니다(아래 「점유」).
- 접근성 단계는 대상 앱이 맨 앞에 있을 필요가 없으며, 사용자의 맨 앞 앱과 포인터를 건드리지 않습니다. 점유 단계는 대상 앱을 앞으로 가져오고, 끝나면 앞에 있던 앱과 포인터 위치를 되돌립니다.
- 공통 엔진(계획 실행, 조건 대기, 안전 정책, 잠금, ref 관리)과 플랫폼 백엔드 trait을 분리했습니다. 새 플랫폼은 `Backend` trait을 구현하면 추가할 수 있습니다.
- 사용자의 실제 Chrome 탭은 이 저장소의 Chrome 확장을 거쳐 `browser_*` 도구로 조작합니다. 데스크톱 도구와 같은 방식으로 계획 전체를 서버 안에서 실행합니다(아래 「브라우저 릴레이」).

## 빌드와 실행

```sh
cargo build --release          # target/release/a11y-autopilot
cargo test                     # GUI 없이 도는 테스트
cargo clippy --all-targets -- -D warnings
```

`Cargo.toml`에는 `rust-version = "1.85"`를 선언했습니다. 실제로 빌드하고 시험한 도구 모음은 macOS의 Rust 1.100과 Linux의 Rust 1.99입니다.

서버는 인자 없이 실행하면 stdin과 stdout으로 MCP(JSON-RPC 2.0, 메시지마다 한 줄)를 주고받습니다. `--version`과 `--help`, 권한을 다루는 `install`·`uninstall`·`status`만 따로 처리합니다(아래 「필요한 권한」). 로그는 stderr로만 나갑니다. `banner`는 서버가 점유 중에 띄우는 배너용 내부 하위 명령이므로 손으로 실행하지 않습니다.

Chrome은 확장의 네이티브 호스트로 이 바이너리를 `a11y-autopilot chrome-extension://<확장 id>/`처럼 실행합니다. 이때는 MCP 서버가 아니라 브라우저 릴레이 호스트로 동작합니다(`native-host [origin]`으로도 실행할 수 있습니다. 아래 「브라우저 릴레이」).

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
| `press` | `target` | 기본 동작을 보냅니다(`AXPress`, AT-SPI의 0번 action). 요소의 동작 목록에 기본 동작이 없으면 아무것도 보내지 않고 `action_unsupported`로 실패합니다. Chrome의 웹 요소처럼 동작이 없는데도 성공으로 답하고 아무 일도 하지 않는 요소를 걸러 내려는 검사입니다. `detail`에 가능한 동작과 `click` 안내를 적습니다. |
| `perform` | `target`, `action` | 이름으로 고른 동작을 보냅니다. `AX` 접두어는 생략할 수 있습니다. |
| `setValue` | `target`, `value` | 값을 설정합니다. 문자열, 숫자, 불리언을 받으며 체크박스는 불리언으로 맞춥니다. |
| `insertText` | `target`, `text` | 편집 가능한 텍스트 요소의 끝에 글자를 덧붙입니다. 바꾸려면 `setValue`를 씁니다. |
| `focus` | `target` | 요소에 포커스를 줍니다. |
| `wait` | `ms` 또는 `until`, `timeoutMs` | `ms`만큼 멈추거나, `until`(아래 `expect`와 같은 형식)이 참이 될 때까지 기다립니다. 한 번에 60초까지 쓸 수 있습니다. |
| `click` | `target`, `takeover: true` | 대상 요소의 화면 영역 가운데를 왼쪽 클릭합니다. 점유 단계입니다. |
| `key` | `key`, `takeover: true` | 키 조합을 보냅니다(예: `return`, `escape`, `cmd+shift+g`, `ctrl+a`). 대상을 받지 않으며 키보드 포커스가 있는 곳으로 갑니다. 점유 단계입니다. |
| `type` | `text`, `takeover: true` | 글자를 키보드 이벤트로 입력합니다. 한글 같은 유니코드를 쓸 수 있고 줄바꿈과 탭도 됩니다. 한 단계에 10000자까지입니다. 대상을 받지 않으며 키보드 포커스가 있는 곳으로 가므로, 먼저 `focus`나 `click`으로 필드를 고릅니다. 점유 단계입니다. |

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
| `action_unsupported` | 요소가 그 동작을 지원하지 않습니다(`press`는 기본 동작이 없는 경우). 아무것도 보내지 않으며, 가능한 동작을 `detail`에 적습니다. |
| `expect_mismatch`, `wait_timeout` | `settleMs`(또는 `timeoutMs`) 안에 조건이 참이 되지 않았습니다. 마지막으로 읽은 값이 `actual`입니다. |
| `app_busy`, `backend_error`, `permission_denied` | 앱이 응답하지 않았거나 접근성 호출이 실패했거나 권한이 없습니다. |
| `banner_failed`, `activation_failed`, `secure_input`, `focus_lost`, `obstructed`, `offscreen`, `input_failed` | 점유 단계가 입력을 보내지 않고 실패했습니다. 아래 「점유」를 참고하세요. (`secure_field`는 점유에서는 키보드 포커스가 비밀번호 필드에 있는 경우입니다.) |

`app`으로 창을 고르지 못하면 아무것도 실행하지 않고 도구 오류를 돌려줍니다.

| 오류 | 의미 |
| --- | --- |
| `invalid_arguments` | `window`와 `app`을 둘 다 주었거나 둘 다 생략했습니다. 빈 문자열도 거절합니다. |
| `no_window` | `app`에 맞는 창이 없습니다. 예: `no window found for app 'Calc'`. |
| `ambiguous_window` | `app`에 맞는 창이 둘 이상입니다. 메시지에 후보 창의 id와 제목이 들어 있으므로, 그 id를 `window`로 주고 다시 호출합니다. 예: `app 'Calculator' matches 2 windows: w1 "Calculator" (Calculator), w3 "Scientific" (Calculator); nothing was run, call again with window set to one of these ids`. |
| `forbidden_app` | `app`이 안전 정책이 거절하는 앱입니다. |
| `takeover_unavailable` | 계획에 점유 단계가 있는데 이 세션은 합성 입력을 보낼 수 없습니다(Wayland, 디스플레이 없음, macOS 권한 없음). 계획의 어떤 항목도 실행하기 전에 거절합니다. |

실행이 중간에 멈추면 결과에 `stopped`가 붙고 도구 결과가 오류(`isError`)로 표시됩니다.

| `stopped.reason` | 의미 |
| --- | --- |
| `cancelled` | 클라이언트가 `notifications/cancelled`를 보냈습니다. 다음 단계를 보내기 전에 멈춥니다. 취소된 요청에는 MCP 규약대로 응답하지 않습니다. |
| `user_intervened` | macOS에서 대상 앱이 맨 앞에 있는 동안 사용자가 키를 누르거나 클릭했습니다. 점유 중에는 대상 앱이 항상 맨 앞이므로 사용자의 키 하나, 클릭 하나가 멈춥니다. 서버 자신이 보낸 합성 입력은 세지 않습니다. |
| `user_abort` | macOS에서 Esc를 1초 안에 두 번 눌렀습니다. 어느 앱에서든 멈춥니다. 점유 중에는 첫 번째 Esc가 먼저 `user_intervened`로 멈추는 경우가 많습니다. |
| `input_busy` | 다른 프로세스가 입력 잠금을 5초 넘게 쥐고 있어서 아무것도 실행하지 않았습니다. |

입력 감시를 만들 수 없으면(권한 없음) 실행은 하되 결과의 `warnings`에 이유를 적습니다.

### 점유(takeover): 합성 키보드·마우스 입력

접근성으로 할 수 없는 조작(`AXPress`가 없는 웹 요소, 직접 그린 화면, 단축키, 파일 대화상자)을 위해 `click`, `key`, `type` 단계가 있습니다. 세 단계는 모두 `"takeover": true`가 있어야 합니다. 없으면 계획 전체를 `invalid_arguments`로 거절하고 아무것도 실행하지 않습니다. `takeover: true`는 이 세 단계에만 쓸 수 있습니다. 접근성 단계(`press`, `setValue`, `insertText`, `focus`, `perform`)로 되는 조작에는 합성 입력을 쓰지 않습니다.

```json
{
  "app": "Finder",
  "items": [
    {"id": "go-to-folder", "steps": [
      {"op": "key", "key": "cmd+shift+g", "takeover": true},
      {"op": "type", "text": "/Users/me/Downloads\n", "takeover": true}
    ]},
    {"id": "open-item", "steps": [
      {"op": "click", "target": {"role": "button", "name": "열기"}, "takeover": true}
    ]}
  ]
}
```

**시작과 종료**

- 점유는 run에서 합성 입력이 필요한 첫 단계에서 시작하고, run 하나에 한 번만 시작합니다. 시작할 때 (1) 모든 화면 위쪽에 배너를 띄우고, (2) 앞에 있던 앱과 포인터 위치를 기록하고, (3) 대상 앱을 앞으로 가져오고 대상 창을 올려 키 창(키를 받고 첫 클릭에 반응하는 창)으로 만듭니다. 사용자의 입력이 멈추기를 기다리지 않고 바로 시작합니다.
- run이 끝나거나 실패하거나 중단되면 배너를 닫고, 앞에 있던 앱과 포인터 위치를 되돌립니다. 입력 잠금은 이 복원이 끝난 뒤에 풉니다. 사용자가 그 사이에 스스로 앱을 바꾸었거나 포인터를 움직였으면 그것은 되돌리지 않습니다. 되돌리지 못한 것과 점유 중에 알게 된 것(예: 클릭 위치를 다른 앱의 창이 덮고 있었음)은 결과의 `warnings`에 적습니다.
- 점유를 시작하지 못하면(배너를 띄울 수 없음, 앱을 앞으로 가져올 수 없음, 대상 창이 키 창이 되지 않음, 보안 입력이 켜져 있음) 입력을 보내지 않고 그 단계가 실패합니다. 같은 run의 뒤쪽 점유 단계는 다시 시도하지 않고 같은 사유로 바로 실패합니다.

**배너**

문구는 「a11y-autopilot이 마우스와 키보드를 사용 중입니다 · Esc 두 번으로 중단」입니다. 모든 화면의 위쪽에 가로로 한 줄씩 띄우며 클릭은 배너를 통과하고 키보드 포커스를 가져가지 않습니다. 배너는 서버가 같은 바이너리의 `banner` 하위 명령으로 띄우는 자식 프로세스입니다. 서버는 자식의 stdin을 열어 두고, 점유가 끝나면 닫습니다. 자식은 stdin이 끝나면 곧바로 종료하므로 서버가 죽어도 배너가 남지 않습니다. 자식이 5초 안에 `ready`를 출력하지 못하면 죽이고 점유를 시작하지 않으며, 점유 도중 배너가 사라지면 그 뒤로는 아무 입력도 보내지 않습니다.

- macOS: 활성화되지 않는 accessory 앱의 NSPanel입니다. 모든 Space와 전체 화면 위에 있고, 메뉴 막대와 노치 아래에 놓입니다.
- Linux X11: 화면(RandR 모니터)마다 override-redirect 창을 띄우고 입력 영역을 비워 클릭이 통과하게 합니다. 글자는 시스템 글꼴에서 한글이 있는 것을 찾아(fontconfig, 없으면 글꼴 디렉터리) 직접 그립니다. 그런 글꼴이 없으면 영문 문구를, 글꼴이 하나도 없으면 글자 없이 띠만 보입니다. 창 이름은 `a11y-autopilot takeover banner`입니다.

**중단**

점유 중에도 기존 중단 수단이 그대로 있습니다. 클라이언트의 취소, macOS에서 사용자의 키 입력·클릭(`user_intervened`)과 Esc 두 번(`user_abort`)입니다. 서버가 보내는 합성 이벤트는 이 감지에 걸리지 않습니다. macOS는 보내는 모든 이벤트의 소스 사용자 데이터에 표식을 넣고, 입력 감시 탭이 표식이 있는 이벤트(그리고 이 프로세스가 보낸 이벤트)를 세지 않습니다. 합성 `key escape`를 두 번 보내도 run이 멈추지 않는 것을 실제 검증으로 확인했습니다. `type`은 16글자마다 중단 여부를 확인하므로 긴 글자도 중간에 멈춥니다. Linux는 사용자 입력 감지가 없어서 점유도 취소로만 멈춥니다.

**입력을 보내기 전에 하는 검사**

입력 하나하나가 다음을 먼저 확인하고, 하나라도 맞지 않으면 아무것도 보내지 않고 실패합니다.

| 실패 사유 | 조건 |
| --- | --- |
| `banner_failed` | 배너를 띄우지 못했거나 점유 도중 배너가 사라졌습니다. |
| `activation_failed` | 대상 앱(창)을 앞으로 가져오지 못했거나 대상 창이 키 창이 되지 않았습니다. 키 창이 아니면 첫 클릭은 창을 활성화하는 데만 쓰이고 키는 다른 창으로 가므로 아무것도 보내지 않습니다. |
| `secure_input` | macOS 보안 입력(Secure Event Input)이 켜져 있습니다. 누군가 비밀번호를 입력 중이거나 앱의 Secure Keyboard Entry가 켜진 상태입니다. 이 동안에는 사용자의 Esc 두 번을 볼 수 없으므로 클릭도 보내지 않습니다. |
| `focus_lost` | 대상 앱 말고 다른 앱(창)이 맨 앞입니다. 키가 엉뚱한 곳으로 가지 않게 합니다. |
| `secure_field` | 키보드 포커스가 비밀번호 필드에 있습니다(`key`, `type`). 비밀번호 필드를 클릭하는 것은 막지 않지만, 그 뒤의 `key`·`type`은 이 사유로 거절합니다(macOS는 포커스가 가는 순간 보안 입력이 켜지므로 `secure_input`일 수 있습니다). |
| `obstructed` | 클릭할 자리에 비밀번호 관리자나 시스템 보안 창이 있습니다(macOS). |
| `offscreen` | 대상 요소에 화면 위의 영역이 없거나(숨김, 크기 0), 클릭할 지점이 어느 화면에도 없습니다. |
| `input_failed` | 플랫폼 호출이 실패했습니다. |

대상 앱이 금지 앱이면 점유 단계가 있는 계획도 `forbidden_app`으로 거절합니다.

**클릭 위치**

`click`은 대상 요소의 프레임 가운데를 화면 좌표(포인트, 왼쪽 위가 원점)로 누릅니다. 점유를 시작해 앱을 앞으로 가져온 뒤에 프레임을 읽습니다. 클릭은 화면 좌표로 가므로 다른 앱의 창이 그 자리를 덮고 있으면 그 창이 받습니다. macOS는 클릭 직전에 그 자리의 요소를 물어, 대상 앱 것이 아니면 `warnings`에 적습니다(금지 앱이면 보내지 않습니다).

**키 조합**

`key`의 값은 수정 키와 키 하나를 `+`로 이은 글자입니다. 대소문자를 구분하지 않습니다.

- 수정 키: `cmd`(`command`, `super`, `meta`), `ctrl`(`control`), `alt`(`opt`, `option`), `shift`. 마지막 요소가 누를 키입니다.
- 키: `return`(`enter`), `escape`(`esc`), `tab`, `space`, `backspace`, `forwarddelete`, `left`·`right`·`up`·`down`, `home`, `end`, `pageup`, `pagedown`, `f1`~`f20`, 글자 `a`~`z`, 숫자 `0`~`9`, 구두점 `` ` - = [ ] \ ; ' , . / ``(이름으로는 `minus`, `equal`, `comma`, `period`, `slash`, `backslash`, `semicolon`, `quote`, `grave`, `leftbracket`, `rightbracket`).
- `delete`는 뜻이 갈려서 받지 않습니다. 뒤로 지우는 키는 `backspace`, 앞으로 지우는 키는 `forwarddelete`입니다. `+` 키 자신은 `shift+equal`로 씁니다. 글자는 `type`으로 입력합니다.
- macOS는 키를 물리 키(ANSI 배열의 가상 키 코드)로 보냅니다. 수정 키는 키 이벤트의 플래그로 실어 보냅니다. Linux는 현재 키보드 배열에서 그 글자의 키 코드를 찾아 수정 키를 실제로 누릅니다.

**글자 입력**

macOS는 글자마다 유니코드 문자열을 실은 키 이벤트를 보내므로(`CGEventKeyboardSetUnicodeString`) 배열과 상관없이 한글도 들어갑니다. 입력 소스가 한글 같은 IME이면 IME가 끼어들 수 있으므로, 점유 전에 영문 입력 소스로 둡니다. Linux X11은 배열에 있는 글자는 그 키로, 없는 글자는 쓰지 않는 키 코드를 잠깐 빌려(키보드 매핑을 바꿨다가 되돌림, xdotool과 같은 방식) 입력합니다. `\n`은 Return 키, `\t`는 Tab 키로 보냅니다.

### `desktop_screenshot {window}`

창의 PNG 이미지를 돌려줍니다.

- macOS는 그 창 하나만 캡처합니다. 창이 뒤에 있어도 됩니다. 1배율(포인트당 픽셀 1개)로 캡처해서 이미지를 작게 유지합니다.
- Linux는 xdg-desktop-portal의 Screenshot 인터페이스를 비대화형으로 호출합니다. 호출하기 전에 이 서버의 앱 ID를 포털에 등록하며, 데스크톱이 그 앱 ID의 스크린샷을 이미 허용해야 합니다(`a11y-autopilot install`로 한 번 등록합니다. 아래 「필요한 권한」). 포털이 거절하면 이유를 담은 오류를 돌려주고, 15초 안에 응답하지 않으면 요청을 취소하고 오류를 돌려줍니다. 응답하지 않는 포털에서는 요청 취소를 기다리는 시간까지 합쳐 약 17초가 걸립니다. 확인 창이 원인일 수 있는 상태(앱 ID가 등록되지 않았거나 저장된 권한이 없는 상태)이면 그 오류에 `install`을 안내하는 문장이 붙습니다. Wayland에서는 창을 잘라낼 수 없어서 전체 화면을 돌려주고 그 사실을 글로 덧붙입니다. X11에서는 AT-SPI가 알려 주는 창 좌표로 잘라냅니다.

## 안전 장치

- **ref 신원 확인**: 동작 직전에 요소의 역할과 이름을 다시 읽어서 ref를 읽었을 때와 비교합니다. 다르면 그 항목을 `stale_ref`로 실패 처리하고 동작을 보내지 않습니다. 비활성 요소는 누르지 않습니다. `{role, name}` 대상은 이름으로 찾는 것이므로, 이름이 바뀌었을 때 창을 다시 훑어서 새 이름의 요소를 찾습니다.
- **금지 앱**: 비밀번호 관리자와 시스템 보안 프로세스(Passwords, 1Password, Bitwarden, KeePassXC, Keychain Access, SecurityAgent, polkit·kwallet·pinentry 대화창 등)는 관찰과 조작을 모두 거절합니다. 창 목록에서 빼고, 이름으로 직접 지정하면 `forbidden_app` 오류를 돌려줍니다. 앱은 번들 ID, 프로세스 이름, 표시 이름으로 판정합니다.
- **비밀번호 필드**: 필드의 역할이 `securetextfield`이면 값을 읽지 않습니다. macOS는 subrole을 확인한 뒤에만 값을 요청하고, 백엔드가 값을 돌려주더라도 엔진이 버립니다. 이런 필드에는 `setValue`와 `insertText`도 보내지 않습니다.
- **사용자 개입 감지(macOS)**: `desktop_run`이 도는 동안에만 listen-only CGEventTap으로 키 입력과 클릭을 셉니다. 이벤트를 막거나 바꾸지 않습니다. 대상 앱이 맨 앞에 있는 상태에서 입력이 들어오면 남은 단계를 멈추고 `user_intervened`를 돌려줍니다. Esc를 1초 안에 두 번 누르면 어느 앱에서든 `user_abort`로 멈춥니다. 탭은 실행이 시작될 때 만들고 끝날 때 없앱니다. 점유로 서버가 보낸 입력은 표식으로 가려내어 세지 않습니다.
- **점유 안전 장치**: 합성 입력은 `takeover: true`가 있는 `click`, `key`, `type` 단계에서만 보냅니다. 화면 위쪽 배너가 떠 있는 동안에만 보내고, 입력마다 배너, 보안 입력, 맨 앞 앱, 비밀번호 필드를 확인합니다(위 「점유」). 비밀번호 관리자와 시스템 보안 창은 합성 입력에서도 거절합니다. 비밀번호 필드에는 글자를 입력하지 않습니다.
- **프로세스 간 입력 잠금**: `desktop_run`은 `~/.cache/a11y-autopilot/input.lock`에 `flock`을 걸고 실행합니다. 최대 5초 기다려도 잠그지 못하면 `input_busy`로 멈춥니다. omp와 pi가 각자 띄운 서버가 같은 화면에서 동시에 조작하지 못하게 하는 장치입니다. `A11Y_AUTOPILOT_LOCK_FILE`로 경로를 바꿀 수 있습니다.
- **Linux의 중단 수단**: Wayland는 전역 키 감시를 허용하지 않으므로 사용자 개입 감지가 없습니다. 실행 중인 계획은 MCP 취소로만 멈출 수 있습니다. 점유 단계가 있는 계획은 Wayland에서 아예 시작하지 않습니다(`takeover_unavailable`).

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
| macOS | 손쉬운 사용(Accessibility) | 필수입니다. 없으면 모든 호출이 `permission_denied`입니다. 합성 입력(점유)을 보내는 데도 같은 권한을 씁니다. |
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

이 두 가지는 스크린샷 권한을 위한 것입니다. 같은 명령이 Chrome 확장용 호스트 매니페스트도 다루며, 그 부분은 두 플랫폼에서 같습니다(아래 「브라우저 릴레이」).

서버는 스크린샷을 요청하기 전에 같은 D-Bus 연결에서 `org.freedesktop.host.portal.Registry.Register`로 이 앱 ID를 포털에 밝힙니다. 포털은 앱 ID와 같은 이름의 데스크톱 항목을 찾고, 그 항목의 `Exec` 프로그램이 있어야 등록을 받아 줍니다. 등록된 앱 ID의 권한은 권한 저장소에서 찾습니다. `install`이 끝나면 포털에 직접 등록해 보고 결과를 보여 줍니다.

**왜 필요한가**: 앱 ID를 밝히지 않은 프로세스는 포털에게 신원 불명의 프로그램입니다. 이런 프로그램이 비대화형으로 스크린샷을 요청하면 최신 xdg-desktop-portal은 사용자에게 접근 확인 창을 띄우도록 데스크톱 백엔드에 요청합니다. MCP 클라이언트가 서버를 부릴 때는 그 창에 답하는 사람이 없어서 15초 시간 제한에 걸립니다. 확인 창이 열려 있는 동안에는 포털이 다른 호출에도 답하지 않으므로, 한 번의 시도가 포털을 멈추게 만들기도 합니다. 그렇다고 빈 앱 ID(앱 ID를 밝히지 않은 요청)에 권한을 줄 수는 없습니다. 그 권한은 앱 ID를 밝히지 않는 모든 프로그램에 열리기 때문입니다. 그래서 서버에 고정 앱 ID를 주고, 그 ID에만 권한을 기록합니다.

- 서버 파일을 옮기거나 지웠다면 새 위치에서 `install`을 다시 실행합니다. 데스크톱 항목의 `Exec` 프로그램이 없으면 포털이 등록을 거절하고, 그러면 확인 창이 다시 뜹니다. `status`는 포털이 거절한 이유를 그대로 보여 줍니다.
- 포털에 `Registry` 인터페이스가 없는 오래된 xdg-desktop-portal에서는 서버가 등록을 건너뛰고 예전처럼 요청합니다. 이때 `install`은 아무 효과가 없으며, `status`는 그 사실을 알려 줍니다.
- 확인 창이 열려 있는 동안 포털이 멈춰 있으면 `install`의 포털 확인도 5초 뒤에 답을 얻지 못하고 종료 코드 1로 끝납니다. 창에 답하거나 `systemctl --user restart xdg-desktop-portal`로 포털을 다시 시작한 뒤 `status`로 확인합니다.

### macOS: `status`로 물려받은 권한을 확인합니다

macOS의 권한은 서버를 띄운 앱(터미널 등)에 속하고, 사용자가 시스템 설정에서만 줄 수 있습니다. 그래서 권한에 관해서는 `install`과 `status`가 같은 일을 합니다. 이 프로세스가 물려받은 권한(손쉬운 사용, 화면 및 시스템 오디오 녹화, 입력 모니터링)을 확인해서 보여 주고, 없는 권한은 시스템 설정에서 어느 앱에 줘야 하는지 안내합니다. 권한을 요청하는 창은 띄우지 않으며, 하나라도 없으면 종료 코드가 1입니다. `uninstall`은 권한에 관해 지울 것이 없습니다. Chrome 확장용 호스트 매니페스트는 별도로 다룹니다(아래 「브라우저 릴레이」).

## 브라우저 릴레이 (Chrome 확장)

사용자가 로그인해 둔 실제 Chrome의 탭을 읽고 조작하는 도구(`browser_tabs`, `browser_observe`, `browser_run`)입니다. Chrome 136부터 기본 프로필에서는 `--remote-debugging-port`가 무시되므로 CDP 포트로 접속하는 방식은 쓸 수 없습니다. 그래서 이 저장소의 Chrome 확장(`extension/`)이 `chrome.debugger`로 탭에 붙고, Native Messaging으로 이 바이너리와 이어집니다. `desktop_*` 도구와 달리 접근성 API가 아니라 Chrome의 디버거 인터페이스로 페이지에 입력 이벤트를 보냅니다. 운영체제의 키보드·포인터 입력은 쓰지 않으며, 대상 탭이 뒤에 있어도 됩니다. 이 도구들에는 손쉬운 사용 같은 운영체제 권한이 필요하지 않습니다.

```
MCP 서버 ──Unix 소켓──▶ 네이티브 호스트 ──stdio 프레임──▶ Chrome 확장 ──chrome.debugger──▶ 탭
omp·pi가 실행            Chrome이 실행                      MV3 서비스 워커
(browser_* 도구)         (같은 바이너리)
```

- MCP 서버와 네이티브 호스트는 같은 바이너리입니다. 도구를 호출할 때마다 소켓(`~/.cache/a11y-autopilot/relay.sock`, `A11Y_AUTOPILOT_RELAY_SOCKET`으로 바꿉니다)에 연결하고, 호스트가 요청을 확장에 전달합니다. 소켓은 권한이 0600이며, 연결한 프로세스의 uid가 같은 사용자일 때만 받습니다. TCP나 WebSocket 포트는 열지 않습니다.
- 확장이 `connectNative`를 부르면 Chrome이 이 바이너리를 호스트로 실행합니다. 첫 인자의 확장 id가 고정 id와 다르면 아무것도 하지 않고 끝납니다.
- 소켓 연결 하나가 탭 하나의 사용권입니다. 같은 탭을 두 서버가 동시에 조작하지 못하며, 나중에 온 호출은 최대 10초 기다린 뒤 `tab_busy`를 돌려줍니다. 연결이 끊기면 사용권이 풀리고 디버거가 탭에서 떨어집니다.
- 소켓이 하나이므로 호스트도 하나만 서비스합니다. 먼저 뜬 호스트가 소켓을 쥐고, 나중에 뜬 호스트(다른 Chrome 프로필 등)는 기다리다가 먼저 뜬 호스트가 끝나면 이어받습니다.
- 계획의 의미(대상 해석, 신원 확인, 조건 대기, 실패 보고)는 이 바이너리가 처리합니다. 확장이 하는 일은 탭 목록, 디버거 연결과 해제, 트리 읽기, 요소 하나에 대한 동작으로 정해져 있고, 임의의 CDP 명령이나 스크립트는 받지 않습니다.

### 설치

1. `a11y-autopilot install`을 실행합니다. Chrome이 네이티브 호스트 매니페스트를 찾는 폴더에 `io.github.zerodice0.a11y_autopilot.json`을 씁니다. macOS는 `~/Library/Application Support/Google/Chrome/NativeMessagingHosts`, Linux는 `${XDG_CONFIG_HOME:-~/.config}/google-chrome/NativeMessagingHosts`입니다. Chromium이나 Edge처럼 다른 브라우저는 `A11Y_AUTOPILOT_NATIVE_HOSTS_DIR`로 그 브라우저의 폴더를 지정합니다. 매니페스트에는 이 바이너리의 절대 경로와, 고정 확장 id 하나만 허용하는 `allowed_origins`가 들어 있습니다. 바이너리를 옮겼다면 다시 실행합니다.
2. Chrome에서 `chrome://extensions`를 열고 개발자 모드를 켠 뒤 「압축해제된 확장 프로그램을 로드합니다」로 이 저장소의 `extension/` 폴더를 고릅니다. `install`이 끝에 그 폴더의 경로를 안내합니다.
3. `a11y-autopilot status`의 `relay` 줄이 `connected (extension …)`이면 연결된 것입니다.

Chrome은 네이티브 메시징 연결이 열려 있는 동안 확장의 서비스 워커를 유지합니다. 호스트가 끊기면 확장이 1초부터 30초까지 간격을 늘려 가며 다시 연결하고, 서비스 워커가 멈춘 경우를 위해 30초마다 알람으로 깨어나 연결을 확인합니다. `uninstall`은 매니페스트만 지웁니다. 확장은 `chrome://extensions`에서 직접 제거합니다. `status`는 릴레이 상태를 보여 주지만 종료 코드에는 반영하지 않습니다. 종료 코드는 지금까지처럼 데스크톱 권한만 따릅니다.

확장 id는 `djdflgmklcdpbbdgelhnkmjdncnpkfcb`로 고정되어 있습니다. `extension/manifest.json`의 `key`(공개키)에서 Chrome이 계산하는 값이며, `src/browser/protocol.rs`의 `EXTENSION_ID`와 같아야 합니다. 둘이 같은지는 테스트가 확인합니다. 저장소에는 공개키만 두고 비밀키는 두지 않습니다. 키를 새로 만들면 확장 id가 바뀌므로 `key`와 `EXTENSION_ID`를 함께 고칩니다.

```sh
openssl genrsa 2048 | openssl pkcs8 -topk8 -nocrypt -out key.pem
openssl rsa -in key.pem -pubout -outform DER | base64 | tr -d '\n'                                                    # manifest.json의 "key"
openssl rsa -in key.pem -pubout -outform DER | openssl dgst -sha256 -binary | head -c 16 | xxd -p | tr '0-9a-f' 'a-p'    # 확장 id
```

### 도구 계약

세 도구 모두 `tab`으로 탭을 고릅니다. `tab`은 `browser_tabs`가 돌려준 탭 id(정수)이거나 제목이나 URL에 포함된 글자입니다. 글자는 탭 하나에만 맞아야 하며, 둘 이상에 맞으면 `ambiguous_tab` 오류입니다.

#### `browser_tabs {query?}`

열려 있는 탭을 나열합니다. `query`는 제목이나 URL에 포함된 글자이며 대소문자를 구분하지 않습니다.

```json
{"tabs":[{"tab":1140900116,"title":"Media tester","url":"http://127.0.0.1:52309/browser_page.html","active":true,"window":1140899001}],"hiddenTabs":1}
```

비밀번호 관리자 웹앱의 탭은 목록에서 빼고 `hiddenTabs`에 개수만 적습니다.

#### `browser_observe {tab, maxDepth?, diff?}`

탭의 접근성 트리를 `desktop_observe`와 같은 형식으로 돌려줍니다. ref는 `[ref=b12]`처럼 `b`로 시작하고, 역할과 이름이 같은 요소에는 같은 ref가 유지됩니다.

```
tab 1140900116 "Media tester" · url http://127.0.0.1:52309/browser_page.html · 34 nodes
- rootwebarea "Media tester" [ref=b1] (focused)
  - heading "Media tester" [ref=b2] (level 1)
  - button "이미지·영상 열기" [ref=b3]
  - group "미리보기 모드" [ref=b6]
    - button "원본" [ref=b7] (pressed)
    - button "제거 결과" [ref=b8]
  - spinbutton "재생 시각(초)" [ref=b10]: "0"
  - securetextfield "비밀번호" [ref=b14]
  - combobox "해상도" [ref=b22]: "720p" (collapsed)
```

- 상태는 `(checked)`, `(pressed)`, `(expanded)`, `(selected)`, `(disabled)`, `(focused)`, `(level N)` 등으로 나옵니다.
- 이름 없는 구조용 요소와, 부모의 이름을 되풀이할 뿐인 글자, 입력란 안쪽의 글자는 뺍니다.
- 노드는 800개까지 보여 줍니다. 더 큰 페이지에서는 긴 목록이 앞쪽 자식만 보여 주고 `- … +N more children not shown`으로 나머지 개수를 적어서 페이지의 어느 부분도 통째로 빠지지 않게 합니다. 이때 트리 끝에 안내 줄이 붙습니다. 확장이 읽는 노드는 10000개까지이고, 넘으면 페이지의 앞부분만 읽었다고 안내합니다.
- `diff: true`는 직전에 읽은 같은 탭의 결과와 비교해서 추가(`+`), 삭제(`-`), 변경(`~`)된 줄만 돌려줍니다.
- 비밀번호 입력란은 역할이 `securetextfield`이고 값이 없습니다.
- `<iframe>` 안의 내용은 읽지 못합니다.

#### `browser_run {tab, items, settleMs?, stopOnMismatch?}`

계획 전체를 한 번에 실행하고 실패한 항목만 돌려받습니다. 항목, `expect`, `settleMs`, `stopOnMismatch`는 `desktop_run`과 같고, 단계의 `op`와 대상이 다릅니다. 사내 웹앱에서 파일을 열고, 미리보기 모드를 바꾸고, 재생 시각을 정하는 작업은 이렇게 한 번에 실행합니다.

```json
{
  "tab": "Media tester",
  "items": [
    {
      "id": "제거 결과 12초",
      "steps": [
        {"op": "setFiles", "target": {"role": "button", "name": "이미지·영상 열기"}, "files": "~/Downloads/clip.mp4"},
        {"op": "click", "target": {"role": "button", "name": "제거 결과"}},
        {"op": "fill", "target": {"role": "spinbutton", "name": "재생 시각(초)"}, "value": 12}
      ],
      "expect": {"target": {"role": "spinbutton", "name": "재생 시각(초)"}, "equals": "12"}
    }
  ]
}
```

단계의 `op`는 다음과 같습니다.

| op | 필드 | 동작 |
| --- | --- | --- |
| `activate` | 없음 | 탭을 맨 앞으로 가져오고 그 창에 포커스를 줍니다. |
| `click` | `target` | 요소의 보이는 부분 가운데를 클릭합니다. 화면 밖이면 스크롤해서 보이게 합니다. 다른 요소가 그 지점을 덮고 있으면 `obscured`로 실패하고 누르지 않습니다. |
| `fill` | `target`, `value` | 입력란, 텍스트 영역, 숫자 입력, 편집 가능한 요소의 내용을 바꿉니다. 문자열과 숫자를 받고, `input`과 `change` 이벤트가 일어납니다. 빈 문자열은 내용을 비웁니다. |
| `type` | `text`, `target?` | `target`의 끝에 글자를 덧붙입니다. `target`이 없으면 포커스가 있는 요소에 넣습니다. |
| `key` | `key`, `target?` | 키 하나를 누릅니다. `Enter`, `Tab`, `Escape`, `Backspace`, `Delete`, `Space`, 방향키, `Home`, `End`, `PageUp`, `PageDown`, `Insert`, `F1`~`F12`, 글자 하나이고, `Control+a`처럼 `Control+`, `Shift+`, `Alt+`, `Meta+`를 앞에 붙일 수 있습니다. `target`을 주면 그 요소에 포커스를 준 뒤 누릅니다. |
| `select` | `target`, `value` 또는 `label` 또는 `index` | `<select>`의 옵션을 고릅니다. `value`가 맞는 옵션이 없으면 보이는 글자(`label`)로도 찾습니다. |
| `setFiles` | `target`, `files` | 파일 입력(`<input type=file>`)에 파일을 지정합니다. 파일 선택 창을 여는 버튼이면 그 버튼을 눌러, 열리려는 선택 창에 파일을 지정합니다. 선택 창은 화면에 나타나지 않습니다. 경로는 절대 경로이거나 `~/`로 시작하는 경로이고, 문자열 하나 또는 배열입니다. 파일이 없으면 아무것도 보내지 않고 `file_not_found`로 실패합니다. |
| `wait` | `ms` 또는 `until`, `timeoutMs` | `desktop_run`과 같습니다. |

대상(`target`)은 `{"ref": "b12"}`, `{"role": "button", "name": "제거 결과"}`, `{"selector": "input[type=file]"}` 중 하나입니다. 이름은 공백을 정리한 뒤 정확히 일치해야 하고, 여러 요소가 맞으면 `ambiguous`입니다. `selector`는 CSS 선택자이며 요소 하나에만 맞아야 합니다. 이름이 같은 요소가 여럿이거나 이름이 없는 요소는 `selector`나 ref로 지정합니다.

`expect`는 `desktop_run`과 같은 조건(`equals`, `pattern`, `state`)에 `contains`(글자를 포함)를 더합니다. 비교하는 글자는 입력란이면 값이고, 그 밖의 요소이면 화면에 보이는 글자입니다. `state`에는 `pressed`, `unpressed`, `expanded`, `collapsed`, `mixed`, `exists`, `gone`도 쓸 수 있습니다.

실행 전에 요소의 역할과 이름을 확장이 다시 읽어서 ref를 읽었을 때와 비교합니다. 다르면 `stale_ref`로 그 항목을 실패 처리하고 아무것도 보내지 않습니다.

결과는 `desktop_run`과 같은 형식이며 `window` 대신 `tab`이 들어 있습니다.

```json
{"tab": 1140900116, "done": 1, "total": 1, "ms": 68, "failures": []}
```

| 실패 사유 | 의미 |
| --- | --- |
| `stale_ref` | 동작 직전에 읽은 역할이나 이름이 ref를 읽었을 때와 달라졌거나, 요소가 사라졌습니다. |
| `not_found`, `ambiguous` | 대상에 맞는 요소가 없거나 둘 이상입니다. `detail`에 후보와 각 후보를 고르는 ref를 적습니다. 페이지가 읽는 한도(10000 노드)를 넘었으면 그 사실도 적습니다. |
| `unknown_ref`, `wrong_tab` | 모르는 ref이거나 다른 탭에서 읽은 ref입니다. |
| `disabled` | 비활성 요소입니다. |
| `secure_field` | 비밀번호 입력란입니다. 값을 읽지도 쓰지도 않으며, `fill`, `type`, 글자 키를 거절합니다. |
| `not_visible`, `obscured` | 클릭할 영역이 보이지 않거나, 다른 요소가 그 지점을 덮고 있습니다. |
| `action_unsupported` | 요소가 그 동작을 지원하지 않습니다. 예: 읽기 전용 입력란, `<select>`가 아닌 요소에 `select`. |
| `option_not_found` | `select`로 고를 옵션이 없습니다. 고를 수 있는 옵션을 `detail`에 적습니다. |
| `file_not_found`, `chooser_timeout` | `setFiles`의 파일이 이 컴퓨터에 없거나, 요소를 눌러도 10초 안에 파일 선택 창이 열리지 않았습니다. |
| `invalid_selector` | `selector`가 올바른 CSS 선택자가 아닙니다. |
| `expect_mismatch`, `wait_timeout` | `settleMs`(또는 `timeoutMs`) 안에 조건이 참이 되지 않았습니다. 마지막으로 읽은 값이 `actual`입니다. |
| `app_busy`, `backend_error` | 확장이 제때 응답하지 않았거나, Chrome이 명령을 거절했습니다. |

실행이 중간에 멈추면 결과에 `stopped`가 붙고 도구 결과가 오류(`isError`)로 표시됩니다.

| `stopped.reason` | 의미 |
| --- | --- |
| `cancelled` | 클라이언트가 `notifications/cancelled`를 보냈습니다. 다음 단계를 보내기 전에 멈춥니다. |
| `user_abort` | 사용자가 Chrome의 「이 브라우저를 디버깅하고 있습니다」 막대에서 취소했습니다. |
| `tab_closed` | 실행 중에 탭이 닫혔습니다. |
| `debugger_detached` | 취소나 탭 닫힘이 아닌 다른 이유로 Chrome이 디버거를 탭에서 뗐습니다. |
| `extension_disconnected` | 확장과의 연결이 끊겼습니다(Chrome 종료, 확장 비활성화 등). |

계획을 시작하기 전에 실패하면 아무것도 실행하지 않고 도구 오류를 돌려줍니다.

| 오류 | 의미 |
| --- | --- |
| `browser_unavailable` | 확장이 연결되어 있지 않습니다. Chrome이 꺼져 있거나, 확장을 로드하지 않았거나, 호스트 매니페스트가 없습니다. 메시지에 설치 순서를 안내합니다. |
| `extension_disconnected`, `extension_not_ready`, `extension_outdated` | 호출 도중 연결이 끊겼거나, 확장이 아직 준비되지 않았거나, 확장의 프로토콜 버전이 이 서버와 다릅니다(확장을 다시 로드합니다). |
| `no_tab`, `ambiguous_tab` | `tab`에 맞는 탭이 없거나 둘 이상입니다. 후보를 메시지에 적습니다. |
| `forbidden_tab` | 비밀번호 관리자 웹앱의 탭입니다. |
| `restricted_tab` | `chrome://` 페이지, 다른 확장의 페이지, `view-source:`, Chrome 웹 스토어처럼 Chrome이 확장에 디버깅을 허용하지 않는 탭입니다. |
| `tab_busy` | 다른 실행이 그 탭을 10초 넘게 쓰고 있습니다. |
| `debugger_busy`, `attach_failed` | 그 탭에 이미 다른 디버거가 붙어 있거나, Chrome이 디버거 연결을 거절했습니다. 이유를 메시지에 적습니다. |
| `relay_timeout`, `relay_error` | 확장이 30초 안에 응답하지 않았거나, 응답을 해석하지 못했습니다. |
| `invalid_arguments` | 인자가 올바르지 않습니다. 메시지에 잘못된 위치를 적습니다. |

### 안전 장치

- **고정된 확장 하나만 허용합니다.** 호스트 매니페스트의 `allowed_origins`에는 위의 확장 id 하나만 있고, 호스트도 실행 인자의 origin을 한 번 더 확인합니다.
- **같은 사용자의 프로세스만 연결합니다.** 소켓 파일은 0600이고 연결할 때 상대 프로세스의 uid를 확인합니다. 웹페이지가 닿을 수 있는 포트는 없습니다.
- **확장의 기능은 고정되어 있습니다.** 호출자가 보낸 스크립트나 CDP 명령은 실행하지 않습니다. 페이지에서 실행하는 함수는 확장에 들어 있는 고정된 글자뿐이며, 호출자의 입력은 인자로만 넘깁니다. 페이지를 이동하는 기능은 없습니다.
- **비밀번호 입력란은 읽지도 쓰지도 않습니다.** Chrome은 접근성 값을 점(•)으로 가려서 보내지만 그 점의 수로 길이가 드러납니다. 그래서 확장이 비밀번호 입력란을 찾아 값과 하위 노드를 없애고 역할을 `securetextfield`로 바꿔 보내며, 서버도 이런 노드의 값을 버립니다. `fill`, `type`, 글자 키는 대상이 비밀번호 입력란이면 거절합니다.
- **비밀번호 관리자 웹앱은 거절합니다.** Bitwarden, 1Password, LastPass, Dashlane, Keeper, NordPass, Enpass, RoboForm, Google 비밀번호 관리자, Proton Pass의 주소(하위 도메인 포함)를 가진 탭은 `browser_tabs`에서 빼고 관찰과 조작을 모두 거절합니다(`forbidden_tab`). 목록은 `src/browser/policy.rs`에 있습니다.
- **Chrome의 알림이 남습니다.** 탭에 디버거가 붙어 있는 동안 Chrome이 「이 브라우저를 디버깅하고 있습니다」 막대를 보여 줍니다. 사용자가 막대에서 취소하면 실행이 멈춥니다. 디버거는 탭을 읽거나 실행한 직후에 떼어 내며, 호출이 끝나지 않고 연결이 끊겨도 호스트가 대신 뗍니다.
- **입력 잠금은 탭 단위입니다.** 같은 탭을 두 서버가 동시에 조작하지 못합니다(위 「구조」). 서로 다른 탭은 동시에 조작할 수 있습니다.

### 한계

- `<iframe>` 안의 내용은 트리에 들어가지 않고 조작할 수도 없습니다.
- 페이지를 이동하는 기능은 없습니다. 조작할 페이지는 사용자가 탭에 열어 둡니다.
- 입력은 Chrome의 디버거 인터페이스로 페이지에 보내므로 운영체제 수준의 입력이 아닙니다. 주소창, 확장 프로그램 메뉴, 운영체제의 파일 선택 창 같은 브라우저 바깥 화면은 조작하지 못합니다. 파일은 `setFiles`로 선택 창을 거치지 않고 지정합니다.
- `fill`은 `input`과 `change` 이벤트를 일으킵니다. 사용자가 이어서 그 입력란을 벗어나면 브라우저가 `change`를 한 번 더 일으킬 수 있습니다. `type`은 항상 끝에 덧붙입니다.
- `key`는 US 자판 기준입니다. 한글처럼 US 자판에 없는 글자는 `type`으로 글자를 삽입합니다.
- 한 번에 하나의 호스트만 서비스합니다. 서로 다른 Chrome 프로필 둘에 확장을 로드하면 먼저 연결한 프로필만 쓸 수 있습니다.
- 확장은 개발자 모드에서 폴더를 로드하는 방식으로만 설치합니다. 확장 스토어 배포는 하지 않습니다.

## 플랫폼별 차이와 한계

### macOS

- 창 id는 서버가 부여하며, 지역화된 앱 이름과 번들 ID로 앱을 찾습니다.
- Electron과 Chromium 계열 앱은 접근성 트리를 비워 두는 경우가 있습니다. 이 서버는 그런 앱의 접근성을 대신 켜지 않습니다.
- 키 입력은 Secure Event Input이 켜져 있는 동안(비밀번호 필드에 포커스가 있거나 터미널의 보안 키보드 입력을 쓸 때) 이벤트 탭에 전달되지 않습니다. 이 구간의 키 입력은 감지하지 못합니다. 그래서 점유는 이 동안 시작하지도, 이어서 보내지도 않습니다(`secure_input`). 터미널의 Secure Keyboard Entry를 켜 둔 채로는 점유 단계를 쓸 수 없습니다.
- 점유는 대상 앱을 앞으로 가져올 때 앱 자신의 접근성 요청(`AXFrontmost`)을 먼저 쓰고, 안 되면 LaunchServices(`open`)를 씁니다. 앞으로 가져온 뒤에는 앱의 `AXFocusedWindow`가 대상 창이 될 때까지 최대 1초 기다리며, 그동안 창을 다시 올립니다. 대상 창이 키 창이 되지 않으면 점유를 시작하지 않고 `activation_failed`로 실패합니다. 창 자신의 `AXFocused`는 AppKit이 키 창에도 false로 돌려주므로 쓰지 않습니다. 앱이 `AXFocusedWindow`를 지원하지 않으면 확인하지 못했다고 결과의 `warnings`에 적고 이어서 보냅니다.
- 앞에 있던 앱을 되돌리는 방법도 같습니다. 번들이 없는 앱은 `AXFrontmost`만 시도합니다.
- `AXPress`는 앱 안에서 처리되는 시간만큼 걸립니다. AppKit 체크박스는 한 번에 약 100 ms가 듭니다.
- 요소의 이름은 `AXTitle`이고, 비어 있으면 `AXDescription`입니다. 둘 다 비어 있는 요소는 이름이 없으므로 `role`만으로 찾거나 ref로 지정해야 합니다.

### Linux

- Wayland에서는 전역 입력 감시가 불가능해서 사용자 개입 감지가 없습니다. 중단 수단은 MCP 취소뿐입니다. X11에서도 현재는 같습니다.
- 점유(합성 입력)는 X11만 지원합니다. `WAYLAND_DISPLAY`가 설정된 세션은 `DISPLAY`(XWayland)가 있어도 Wayland로 보고 거절하며, XTEST 확장이 없는 X 서버도 거절합니다. 창은 `_NET_ACTIVE_WINDOW`로 활성화하고(창 관리자가 없으면 올리고 입력 포커스를 직접 줍니다), 클릭 좌표는 AT-SPI Component의 화면 좌표(extents)를 씁니다. 접근성 창에 맞는 X 창은 `_NET_WM_PID`와 창 제목, 위치로 고릅니다. 비밀번호 필드에 포커스가 있는지는 창의 접근성 트리에서 비밀번호 필드를 찾아 확인합니다(250 ms마다 다시 찾음). 트리가 3000개 노드를 넘거나 읽는 데 1.5초가 넘게 걸려 전체를 확인하지 못하면 비밀번호 필드가 아니라고 말할 수 없으므로, 키보드 입력(`key`, `type`)을 보내지 않고 `input_failed`로 실패합니다(큰 웹 페이지가 그렇습니다). `click`은 이 검사를 하지 않습니다.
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

요소가 630개인 GTK 3 창(목록 600행)에서 `8a62e46`과 비교한 결과입니다. 격리한 KDE Wayland 세션에서 10회씩 번갈아 실행했고, 값은 MCP 왕복 시간의 중앙값입니다. 다른 작업이 함께 돌던 장비(1분 평균 부하 3~5)에서 쟀으므로 절대값보다 배율을 참고합니다.

| 호출 | 이전 | 이후 | 배율 |
| --- | ---: | ---: | ---: |
| `desktop_run` 이름으로 `press`(창 id, 두 번째 호출부터) | 226.5 ms | 1.3 ms | 171배 |
| `desktop_run` 이름으로 `press`(앱 이름, 두 번째 호출부터) | 223.4 ms | 2.0 ms | 113배 |
| `desktop_run` `expect`만 확인 | 231.7 ms | 1.2 ms | 201배 |
| `desktop_run` 서로 다른 이름 20개 `press` | 242.3 ms | 7.8 ms | 31배 |
| `desktop_run` 이름으로 `press`(서버를 켠 뒤 첫 호출) | 228.9 ms | 16.8 ms | 14배 |
| `desktop_run` 없는 이름(`not_found`) | 229.8 ms | 16.0 ms | 14배 |
| `desktop_observe` | 324.1 ms | 16.2 ms | 20배 |
| `desktop_observe`(`diff`) | 307.7 ms | 16.5 ms | 19배 |
| `desktop_run` ref로 `press` | 1.8 ms | 1.2 ms | 1.6배 |

- 창 전체를 읽는 호출의 시간은 대부분 GTK가 요소 630개의 상태를 계산하는 시간입니다. 이름으로 여러 번 누르는 호출은 누를 때마다 대상 확인, 동작 유무 확인, 동작에 왕복이 따로 필요합니다.
- macOS 체크박스 시간은 서버 오버헤드가 아니라 앱의 처리 시간입니다. Swift로 `AXUIElementPerformAction`을 직접 호출해도 체크박스 한 번에 약 100 ms가 걸렸습니다.
- 사용자의 맨 앞 앱은 모든 macOS 실행에서 바뀌지 않았습니다.
- 비교용 참고 수치입니다(이 서버가 아니라 과제 배경에서 따로 측정한 값입니다). omp `computer`로 같은 계산기 작업을 하면 41.7초이고, macOS AX를 직접 호출하면 0.46~0.53초입니다.
- 사용자 개입 감지는 합성 키 입력으로 확인했습니다. 다른 앱이 맨 앞일 때의 입력은 무시하고, 대상 앱이 맨 앞일 때의 입력은 `user_intervened`로, Esc 두 번은 `user_abort`로 멈췄습니다.
- 점유 시나리오(`takeover`)를 Linux X11(컨테이너의 Xvfb 1280×800, openbox, AT-SPI, GTK3 시험 앱)에서 실행해 통과했습니다. 클릭 1회, Esc 두 번, 한글을 섞은 글자 입력, 키 편집으로 이루어진 4개 항목이 모두 통과했습니다(서버 시간 약 1.8초이고 그중 1.2초는 계획의 `wait`입니다). 배너 창은 계획 동안 하나 떠 있다가 사라졌고, 앞에 있던 창과 포인터가 돌아왔으며, 비밀번호 필드의 `key`·`type`은 `secure_field`로 거절했습니다. 대문자, 기호, 악센트 문자, 한글, 이모지가 섞인 문자열이 그대로 입력됐고, 실행 중 다른 창이 앞으로 오면 `focus_lost`로 멈췄습니다. 서버를 강제로 종료하면 배너가 1초 안에 사라졌습니다. Wayland와 `DISPLAY`가 없는 세션은 계획의 어떤 항목도 실행하기 전에 `takeover_unavailable`로 거절했습니다.

## 검증 방법

기본 `cargo test`는 GUI 없이 가짜 백엔드로 엔진을 검증합니다. 기대값 불일치, `stale_ref`, 취소, 입력 잠금 대기, 금지 앱, 비밀번호 필드, ref 유지, diff, 프로토콜 처리를 다룹니다. 실제 데스크톱이 필요한 검증은 기본 실행에서 빠져 있습니다.

```sh
cargo test -- --ignored                       # 실제 백엔드에 창 목록을 요청하는 스모크 테스트
scripts/verify_live.py                        # 기본: macOS는 calculator, checkboxes, extras, Linux는 checkboxes, extras
scripts/verify_live.py --scenario calculator  # macOS: 계산기 곱셈 10개
scripts/verify_live.py --scenario checkboxes  # 체크박스 앱(AppKit/GTK3) 홀수 10개
scripts/verify_live.py --scenario extras      # setValue, insertText, focus, 비밀번호 필드, diff, 스크린샷
scripts/verify_live.py --scenario guard       # macOS: 사용자 개입 감지(합성 키 입력)
scripts/verify_live.py --scenario takeover    # 점유: click·key·type, 배너, 되돌리기, 비밀번호 필드 거절
scripts/verify_live.py --scenario takeover-guard  # macOS: 점유 중 사용자의 키와 Esc 두 번이 run을 멈추고 모두 되돌림

# Linux: 화면에 창을 띄우지 않는 격리 세션에서 실행
scripts/isolated_session.sh /usr/bin/python3 scripts/verify_tracking.py --binary target/release/a11y-autopilot
scripts/isolated_session.sh /usr/bin/python3 scripts/benchmark_linux.py --baseline <이전 바이너리> --candidate target/release/a11y-autopilot
```

- 실제 검증은 모두 서버를 stdio로 실행하는 MCP 클라이언트(`scripts/mcp_client.py`)를 통해 진행합니다. 시험 앱은 검증이 끝나면 종료합니다.
- `verify_tracking.py`는 GTK 3 시험 앱을 무작위로 바꾸면서(추가, 삭제, 이동, 이름 변경 등) `diff`가 실제 창과 같은지, 이름으로 찾은 결과(`not_found`, `ambiguous` 포함)가 맞는지 확인합니다. `--seed`로 재현하고, `--no-listbox`로 캐시를 한 번에 읽는 경로를 시험합니다.
- `guard` 시나리오는 계산기와 시험 앱을 잠깐 맨 앞으로 가져온 뒤 원래 앱을 복원하므로 기본 실행에 포함하지 않습니다.
- `takeover`와 `takeover-guard` 시나리오는 시험 앱을 맨 앞으로 가져오고 포인터를 움직이며 키를 보내므로 기본 실행에 포함하지 않습니다. 실행하는 동안에는 마우스와 키보드를 만지지 않습니다. 사용자의 입력은 점유를 멈추게 하므로(`user_intervened`) 시나리오가 실패합니다. Linux의 `takeover`는 X11 세션에서 시험 앱(GTK3)을 띄워 실행하며, 배너와 포인터 확인에는 `xdotool`이 필요합니다. 없으면 그 확인만 건너뜁니다.
- Linux에서는 시스템 python3(`/usr/bin/python3`, python-gobject와 GTK 3 필요)로 시험 앱을 띄우고 세션 환경 변수를 넘겨야 합니다. 스크린샷 확인을 빼려면 `--no-screenshot`을 씁니다. 스크린샷 확인까지 통과하려면 시험에 쓰는 바이너리로 먼저 `install`을 실행합니다. 하지 않으면 확인 창 때문에 포털 오류가 나며, 스크립트는 이를 문서화된 동작으로 처리합니다.
- 임시 서버 하나로 호출해 보려면 `scripts/mcp_client.py windows '{"app":"Calculator"}'`처럼 실행합니다.

브라우저 릴레이는 두 단계로 검증합니다.

```sh
cargo test                                                    # 브라우저가 필요 없는 테스트
python3 scripts/verify_browser.py                             # 실제 Chrome(Chrome for Testing)에 확장을 로드해서 하는 검증
python3 scripts/verify_browser.py --use-install --idle 60     # install 명령으로 매니페스트를 쓰고, 60초 쉰 뒤에도 연결이 유지되는지 확인
```

- `tests/browser_relay.rs`는 실제 바이너리를 호스트와 MCP 서버로 띄우고, 시험이 Chrome과 확장의 역할을 합니다. 계획 한 건이 MCP 서버에서 호스트와 확장을 거쳐 돌아오는 길, 확장 id 검사, 호스트 종료와 소켓 정리, 호스트 둘이 있을 때의 인계, `install`·`uninstall`(macOS)을 다룹니다. 단위 테스트는 `src/browser/` 안에 있고, 가짜 확장(`src/browser/fake.rs`)이 페이지 하나를 흉내 냅니다.
- `scripts/verify_browser.py`는 임시 프로필로 Chrome for Testing(또는 Chromium)을 띄워 확장을 로드하고, 실제 바이너리를 MCP로 구동합니다. 호스트 매니페스트도 그 임시 프로필 안에 쓰고 소켓도 임시 폴더에 두므로 사용자의 Chrome과 설정은 건드리지 않으며, 끝나면 브라우저와 임시 폴더를 지웁니다. Google Chrome 137부터는 `--load-extension`을 무시하므로 이 검증에 쓰지 못합니다. Chrome for Testing이나 Chromium(Playwright의 Chromium 포함)을 `--chrome` 또는 `CHROME_FOR_TESTING`으로 지정합니다.
- 이 검증은 계획 한 번으로 「이미지·영상 열기」 버튼에 파일을 지정하고, 「제거 결과」 버튼을 누르고, 숫자 입력에 12를 넣는 작업까지 다룹니다. 그 밖에 입력란, 선택 목록, ref, 선택자, 실패 사유, 대기, 동시 실행, 탭 닫힘, 제한된 탭, 호스트 강제 종료 뒤 재연결, 큰 페이지를 확인합니다.

## 저장소 구조

```
src/
  main.rs                 진입점(--version, --help, stdio 서버)
  lib.rs
  mcp.rs                  MCP stdio: JSON-RPC, 취소 알림, 종료 처리
  tools.rs                도구 정의(스키마)와 인자 검사, 결과 포장
  cancel.rs               취소 토큰
  lock.rs                 프로세스 간 입력 잠금(flock)
  keys.rs                 키 조합(`cmd+shift+g`) 파서
  banner.rs               점유 배너 자식 프로세스(시작, ready 대기, 종료)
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
    takeover.rs           점유 세션 trait과 오류
    x11_logic.rs          X 서버 없이 시험하는 X11 논리(세션 종류, 키심, 키 매핑, 창 고르기)
    fake.rs               테스트용 메모리 백엔드
    macos/                AX FFI, 앱 탐색, 입력 감시(이벤트 탭), 창 캡처, 합성 입력(synth.rs), 점유(takeover.rs), 배너 창(banner.rs)
    linux/                AT-SPI D-Bus 클라이언트, xdg-desktop-portal 스크린샷과 앱 ID 등록, 포털 권한 저장소 클라이언트, X11 점유(x11.rs), 배너 창(banner.rs)
  browser/                브라우저 릴레이
    mod.rs                구조 설명, 소켓 경로
    protocol.rs           호스트 이름, 확장 id, 오류 코드, 탭 형식
    frame.rs              Native Messaging 프레임(4바이트 길이와 JSON)
    hub.rs                호스트 안의 중계: 탭 사용권, 요청 전달
    host.rs               네이티브 호스트 실행: 소켓, 호스트 하나만 서비스
    client.rs             MCP 서버 쪽 소켓 클라이언트
    ax.rs                 확장이 보낸 트리를 텍스트로 출력, ref 표
    plan.rs               계획 모델과 파서
    run.rs                계획 실행: 대상 해석, 신원 확인, 조건 대기
    policy.rs             제한된 탭과 거절하는 웹앱
    tools.rs              browser_tabs, browser_observe, browser_run
    fake.rs               테스트용 가짜 확장
  setup/                  install, uninstall, status 명령(Linux: 데스크톱 항목과 권한 저장, macOS: 권한 확인, 두 플랫폼: Chrome 호스트 매니페스트)
extension/                Chrome 확장(MV3, 번들러 없는 ES 모듈)
tests/
  stdio.rs                실제 바이너리를 stdio로 띄우는 테스트
  browser_relay.rs        호스트와 MCP 서버를 실제 프로세스로 띄우는 브라우저 릴레이 테스트
  fixtures/               시험 앱(AppKit, GTK3), 합성 키 입력 도구, 화면 상태 조회 도구(커서, 배너 창), 브라우저 릴레이 시험 페이지
scripts/
  mcp_client.py           최소 MCP 클라이언트
  verify_live.py          실제 데스크톱 검증
  verify_tracking.py      무작위 변경과 실제 창 대조(Linux)
  benchmark_linux.py      두 바이너리의 속도 비교(Linux)
  isolated_session.sh     가상 KWin과 별도 버스로 명령 실행(Linux)
  verify_browser.py       Chrome for Testing과 확장으로 하는 브라우저 릴레이 검증
```

## 라이선스

MIT 라이선스입니다. 전문은 [LICENSE](LICENSE)에 있습니다.
