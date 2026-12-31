# a11y-autopilot

접근성(AX) API로 데스크톱 앱을 조작하는 MCP 서버입니다. 접근성으로 되지 않는 조작에 한해, 계획이 명시한 단계에서만 키보드·마우스 입력을 합성해서 보냅니다(아래 「합성 입력」). omp와 pi가 같은 바이너리를 MCP stdio 서버로 등록해서 함께 쓰도록 만들었습니다. macOS(AX)와 Linux(AT-SPI2)를 지원하고, 접근성 도구는 Linux의 Wayland와 X11에서 같은 방식으로 동작합니다. 합성 입력은 macOS, Linux X11, KDE Wayland(KWin), Umbriel, sway, GNOME에서 보낼 수 있습니다. 환경마다 되는 일은 아래 「지원 범위」 표에 있습니다.

## 목적

omp 내장 `computer` 기능은 입력 호출 하나마다 0.5초 안팎의 고정 시간이 듭니다. 그래서 계산기의 버튼을 하나씩 눌러 곱셈 10개를 계산하는 작업에 40초가 넘게 걸립니다. 이 서버는 계획 전체를 서버 안에서 실행합니다. 단계마다 모델이나 프로세스 사이를 오가지 않으므로, 같은 작업이 1초 안에 끝납니다.

- 기본 조작은 접근성 API의 action, value, text 인터페이스로만 합니다. 합성 키보드·포인터 입력은 계획의 단계가 `background: true`나 `takeover: true`로 허용할 때만 보냅니다(서버의 환경 변수로 기본 방식을 정할 수 있습니다. 아래 「서버의 입력 정책」). `takeover`는 사용자의 포인터와 키보드를 점유하므로 모든 화면 위쪽에 배너를 띄웁니다. `background`는 대상 창에만 입력을 전달합니다. Linux에서는 입력을 접근성 동작으로 바꿔 보내고, X11에서 확인된 툴킷의 창에는 별도의 포인터와 키보드로도 보냅니다.
- 접근성 단계는 대상 앱이 맨 앞에 있을 필요가 없으며, 사용자의 맨 앞 앱과 포인터를 건드리지 않습니다. 점유 단계는 대상 앱을 앞으로 가져오고, 끝나면 앞에 있던 앱과 포인터 위치를 되돌립니다.
- Linux에서는 앱을 비공개 데스크톱에서 열어 사용자의 화면, 포인터, 키보드, 클립보드를 건드리지 않고 조작할 수 있습니다(아래 「비공개 데스크톱(Linux)」).
- 접근성 요소가 없는 앱은 스크린샷을 찍고 그 이미지의 픽셀 좌표로 조작합니다(아래 「접근성이 없는 앱」).
- 공통 엔진(계획 실행, 조건 대기, 안전 정책, 잠금, ref 관리)과 플랫폼 백엔드 trait을 분리했습니다. 새 플랫폼은 `Backend` trait을 구현하면 추가할 수 있습니다.
- 사용자의 실제 Chrome 탭은 이 저장소의 Chrome 확장을 거쳐 `browser_*` 도구로 조작합니다. 데스크톱 도구와 같은 방식으로 계획 전체를 서버 안에서 실행합니다(아래 「브라우저 릴레이」).

## 지원 범위

| 환경 | 접근성 읽기·동작 | 창 캡처 | takeover 입력 | background 입력 | 포인터 복원 | 한글 `type` |
| --- | --- | --- | --- | --- | --- | --- |
| macOS | 지원(AX) | 그 창만 찍습니다. | 지원(CGEvent) | 지원(제한이 있습니다) | 지원 | 지원 |
| Linux X11 | 지원(AT-SPI2) | 그 창만 찍습니다. Composite 확장을 쓸 수 없으면 다른 창이 덮은 창은 찍지 못합니다. | 지원(XTest) | 접근성 동작을 지원합니다. Openbox에서는 GTK 3·GTK 4 창(직접 그린 화면 포함)에 포인터와 키도 보내고, Chromium·Electron 창에는 일부만 보냅니다. Qt 창은 접근성 동작만 됩니다. | 지원 | 지원 |
| Linux KDE Wayland(KWin) | 지원(AT-SPI2) | 그 창만 찍습니다(`install` 필요). 실패하면 포털 스크린샷에서 잘라 냅니다. | 지원(RemoteDesktop 포털) | 접근성 동작으로만 지원 | 지원 | 지원(KWin과 libei의 글자 입력 기능이 필요합니다) |
| Linux Umbriel | 지원(AT-SPI2) | 그 창만 찍습니다. | 지원(가상 키보드·포인터 프로토콜) | 접근성 동작으로만 지원 | 지원 | 지원 |
| Linux sway | 지원(AT-SPI2) | 화면에서 창 자리를 잘라 냅니다. 위에 겹친 창도 보이고, 창이 화면 하나 안에 완전히 들어 있어야 합니다. | 지원(가상 키보드·포인터 프로토콜) | 접근성 동작으로만 지원 | 지원(커서 위치를 읽을 수 있을 때) | 지원 |
| Linux GNOME(Wayland) | 지원(AT-SPI2) | 포털의 전체 화면만 받으며, 그 이미지는 좌표로 쓸 수 없습니다. 화면(`display`) 캡처는 좌표로 쓸 수 있습니다. | 화면(`display`)을 대상으로만 지원(RemoteDesktop 포털) | `key`와 `type`만 접근성 동작으로 지원 | 없음 | `background`로만 지원 |

그 밖의 Wayland 컴포지터는 제공하는 프로토콜에 따라 다릅니다. 가상 키보드·포인터 프로토콜이나 RemoteDesktop 포털이 있으면 GNOME처럼 `display`를 대상으로 점유할 수 있고, 화면 캡처 프로토콜이나 ScreenCast 포털이 있으면 `display` 이미지를 좌표로 쓸 수 있습니다. 실제로 확인한 환경은 격리한 GNOME 51.2와 sway 1.12이며, 다른 컴포지터(labwc 등)는 확인하지 않았습니다.

사용자의 입력을 감지해 실행을 멈추는 기능은 macOS와 Linux X11에서 쓸 수 있고, Wayland에서는 점유 중에만, 컴포지터가 필요한 프로토콜을 제공할 때 쓸 수 있습니다(아래 「중단」). 지금 세션에서 무엇을 쓸 수 있는지는 `desktop_info`가 알려 줍니다. 자세한 조건은 아래 「플랫폼별 차이와 한계」에 있습니다.

## 빌드와 실행

```sh
cargo build --release          # target/release/a11y-autopilot
cargo test                     # GUI 없이 도는 테스트
cargo clippy --all-targets -- -D warnings
```

`Cargo.toml`에는 `rust-version = "1.85"`를 선언했습니다. 실제로 빌드하고 시험한 도구 모음은 macOS의 Rust 1.100과 Linux의 Rust 1.99입니다.

서버는 인자 없이 실행하면 stdin과 stdout으로 MCP(JSON-RPC 2.0, 메시지마다 한 줄)를 주고받습니다. `--version`과 `--help`, 저장한 계획을 다루는 `run`·`plans`(아래 「계획 저장과 재실행」), 권한과 Java 접근성을 다루는 `install`·`uninstall`·`status`만 따로 처리합니다(아래 「필요한 권한」). 로그는 stderr로만 나갑니다. `banner`는 서버가 점유 중에 띄우는 배너용 내부 하위 명령이므로 손으로 실행하지 않습니다.

Chrome은 확장의 네이티브 호스트로 이 바이너리를 `a11y-autopilot chrome-extension://<확장 id>/`처럼 실행합니다. 이때는 MCP 서버가 아니라 브라우저 릴레이 호스트로 동작합니다(`native-host [origin]`으로도 실행할 수 있습니다. 아래 「브라우저 릴레이」).

사용 순서는 다음과 같습니다.

1. `desktop_windows`로 창 id를 얻습니다. 앱이 실행 중이 아니면 `desktop_open`으로 엽니다. 대상 앱에 창이 하나뿐이고 `{role, name}`으로 요소를 지정할 수 있으면 이 단계를 건너뛰고 `desktop_run`에 `app`을 줍니다.
2. `desktop_observe`로 창의 접근성 트리와 `[ref=eN]` 핸들을 읽습니다. 찾는 요소가 정해져 있으면 `desktop_find`로 그 요소만 찾습니다. 요소 이름을 이미 알고 있으면 건너뛸 수 있습니다.
3. `desktop_run`으로 계획 전체를 한 번에 실행하고, 실패한 항목만 돌려받습니다. 결과의 `window`에는 계획이 끝난 창의 id가 들어 있어서 이후 호출에 그대로 쓸 수 있습니다.
4. 접근성 트리에 필요한 요소가 없으면 `desktop_screenshot`으로 이미지를 받고, 그 픽셀 좌표를 `desktop_run`의 `at`에 줍니다. GNOME에서는 창 대신 화면(`display`)을 찍고 같은 `display`로 실행합니다.
5. 다시 할 작업이면 `desktop_run`에 `saveAs`를 주어 계획을 저장합니다. 다음부터는 관찰하지 않고 `plan` 이름으로 실행하거나, 모델 없이 `a11y-autopilot run <이름>`으로 실행합니다.

## 도구 계약

창 하나를 받는 도구는 `window`(창 id)와 `app`(앱 이름) 중 정확히 하나로 창을 지정합니다. `app`은 그 앱의 창이 하나일 때만 쓸 수 있습니다. `desktop_run`, `desktop_screenshot`, `desktop_record`, `desktop_annotate`, `desktop_find`는 `display`(화면)도 받습니다. `active`와 `all`을 받는지는 도구마다 다르므로 각 절에서 설명합니다.

입력을 보낸 뒤의 첫 `desktop_observe`, `desktop_find`, `desktop_screenshot`은 화면이 갱신되도록 잠깐 기다립니다(Linux는 최대 0.6초, macOS는 최대 1.5초). 그보다 늦게 바뀌는 값은 `expect`나 `wait`로 확인합니다.

### `desktop_info {}`

데스크톱 세션의 상태를 확인합니다.

- `platform`은 `macos`, `linux-wayland`, `linux-x11`, `linux-headless` 중 하나입니다.
- `displays`는 화면마다 `id`, `name`, `x`, `y`, `width`, `height`, `scale`, `primary`를 담습니다. 이 `id`를 다른 도구의 `display`에 씁니다.
- `capabilities`는 `capture`, `frames`(프레임 녹화), `audio`(시스템 오디오 녹음), `takeover`, `background`, `clipboard`, `userInputWatch`를 담습니다. 쓸 수 있으면 `true`이고, 쓸 수 없으면 이유를 적은 글자입니다. 서버가 비밀번호 필드 입력을 허용하면 `secureFieldInput: true`가 더 나옵니다.
- 서버에 입력 정책을 정했으면 `takeoverPolicy`에 그 값이 나옵니다(아래 「서버의 입력 정책」).
- 저장한 계획이 있으면 `plans`에 이름이 나옵니다(아래 「계획 저장과 재실행」).
- `focusedWindow`는 포커스가 있는 창이며 형식은 `desktop_windows`의 행과 같습니다. 화면 잠금(`screenLocked`), 화면 절전(`displayAsleep`, macOS), 보안 입력(`secureInput`, macOS)은 알 수 있을 때만 나옵니다. 읽지 못한 것이 있으면 `warnings`에 이유를 적습니다.

### `desktop_windows {app?, title?, titlePattern?, waitMs?}`

실행 중인 앱의 최상위 창을 나열합니다. Linux에서는 접근성 버스에 등록하지 않은 앱의 창도 X 서버나 컴포지터(KWin, Umbriel, sway)에서 읽어 함께 나열합니다.

| 인자 | 설명 |
| --- | --- |
| `app` | 앱 이름, 번들 ID 또는 프로세스 이름입니다. 대소문자를 구분하지 않으며, 정확히 일치하는 앱이 있으면 그 앱만 고르고 없으면 이름에 포함된 앱을 고릅니다. macOS에서는 지역화된 이름(`계산기`), 번들 ID(`com.apple.calculator`), 프로세스 이름(`Calculator`)이 모두 맞습니다. |
| `title` | 창 제목에 포함된 글자입니다. 대소문자를 구분하지 않습니다. |
| `titlePattern` | 창 제목과 맞춰 볼 정규식입니다. 대소문자를 구분하고, 앵커가 없으면 제목의 일부만 맞아도 됩니다. `title`과 함께 쓸 수 없습니다. |
| `waitMs` | 조건에 맞는 창이 나타날 때까지 기다리는 최대 시간입니다. 기본값은 0이고 10000까지 쓸 수 있습니다. |

결과 형식의 예시입니다. 위치와 크기는 예로 든 값입니다.

```json
{"windows":[{"app":"계산기","appId":"com.apple.calculator","focused":true,"height":408,"id":"w1","pid":19539,"title":"계산기","width":230,"x":100,"y":80}]}
```

`x`, `y`, `width`, `height`는 창의 화면 위치와 크기이며 알 수 있을 때만 나옵니다. `focused`와 `minimized`는 해당하는 창에만 `true`로 나옵니다.

창 id(`w1`)는 서버가 살아 있는 동안 같은 창에 계속 붙어 있습니다. 서버 인스턴스마다 id가 따로 부여되므로, omp와 pi가 각자 띄운 서버의 id를 서로 바꿔 쓸 수 없습니다. 안전 정책이 거절하는 앱은 목록에서 빼고 `hiddenApps`에 개수만 적습니다. 읽지 못한 앱이 있으면 `warnings`에 이유를 적고, 5개를 넘으면 나머지 개수만 한 줄로 적습니다.

### `desktop_observe {window | app, ref?, maxDepth?, maxNodes?, diff?, screenshot?}`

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
- macOS의 이름은 title이고, title이 없으면 description입니다. 둘 다 없는 입력 컨트롤은 연결된 레이블(`AXTitleUIElement`)의 글자를 이름으로 씁니다. Linux의 이름은 AT-SPI의 Name입니다.
- 상태는 `(checked)`, `(mixed)`, `(selected)`, `(disabled)`, `(focused)`입니다. 최소화한 창이면 첫 줄에 `(minimized)`가 붙습니다.
- ref는 같은 요소를 여러 번 읽어도 유지됩니다. 요소의 역할이나 이름이 바뀌면 새 ref가 발급되고, 이전 ref는 읽었을 때의 정체성을 그대로 기억합니다.
- 노드는 기본으로 800개까지 읽고 `maxNodes`로 5000개까지 늘릴 수 있습니다. 잘렸으면 마지막 줄에 표시합니다. 얕은 층부터 읽으므로 깊은 층이 먼저 잘립니다. 읽는 시간은 macOS에서 20초, Linux에서 6초로 제한합니다. `maxDepth`는 창을 0층으로 셉니다.
- `ref`를 주면 그 요소와 그 아래만 읽으며, 이때는 그 요소가 0층입니다. `ref`와 `diff: true`는 함께 쓸 수 없습니다.
- `diff: true`이면 같은 창을 직전에 읽은 결과와 비교해서 추가된 줄(`+`), 사라진 줄(`-`), 바뀐 줄(`~`)만 돌려줍니다. 직전 결과가 없으면 전체 트리를 돌려줍니다.
- `screenshot: true`이면 트리와 함께 창 이미지와 frame 줄을 돌려줍니다(아래 `desktop_screenshot`). 캡처에 실패하면 오류와 트리를 함께 돌려줍니다.
- 창 틀 말고는 접근성 요소가 없으면 스크린샷과 `at` 좌표를 쓰라는 안내 줄이 붙습니다.
- 비밀번호 필드(`securetextfield`)의 값은 읽지도 돌려주지도 않습니다. 이름은 120자, 값은 200자를 넘으면 앞부분만 싣고 남은 글자 수를 적습니다.

### `desktop_find {window | app | display, role?, name?, value?, limit?, at?, focused?}`

조건에 맞는 요소만 찾습니다. 창을 지정하면 결과는 `desktop_observe`와 같은 형식의 줄이며, ref도 똑같이 쓸 수 있습니다. 찾는 방식은 세 가지이고 한 호출에 하나만 씁니다.

| 인자 | 설명 |
| --- | --- |
| `role`, `name`, `value` | 역할, 이름, 값에 포함된 글자입니다. 대소문자를 구분하지 않고, 여러 개를 주면 모두 맞는 요소만 고릅니다. |
| `limit` | 돌려줄 요소의 최대 개수입니다. 기본값은 20이고 200까지 쓸 수 있습니다. |
| `at` | `{"x", "y", "frame"?}` 형식의 스크린샷 픽셀 좌표입니다. 그 자리에 있는 요소를 돌려줍니다. |
| `focused` | `true`이면 포커스가 있는 요소를 돌려줍니다. |

노드는 5000개까지 훑습니다. 창을 끝까지 읽지 못했으면 결과에 `partial search`라고 적으므로, 이때는 찾지 못했더라도 요소가 없다고 판단하지 않습니다.

어느 창인지 모를 때는 창 없이 두 가지로 찾을 수 있습니다.

- `{"focused": true}`는 시스템 전체에서 키보드 포커스가 있는 요소를 찾습니다.
- `{"display": "all", "at": {"x": -10, "y": 30}}`은 화면의 한 지점에 있는 요소를 찾습니다. `display`는 화면 id, `active`, `all` 중 하나입니다. `at`에 `frame`이 없으면 전역 화면 좌표이고(주 화면의 왼쪽이나 위에 있는 화면은 음수입니다), `frame`을 주면 그 스크린샷의 픽셀 좌표입니다.

결과는 창과 요소를 함께 담으며, 찾지 못하면 `window`와 `element`가 `null`입니다. 지점이 화면 밖이면 `offscreen`, 안전 정책이 거절하는 앱이면 `forbidden_app`입니다.

```json
{"window": {"id": "w1", "app": "계산기", "title": "계산기", "focused": true}, "element": "- button \"7\" [ref=e18] actions=press", "ref": "e18"}
```

Umbriel과 sway는 창이 겹친 순서를 알려 주지 않으므로, 한 지점에 창이 여럿이면 추측하지 않고 오류를 돌려줍니다. GNOME처럼 창의 위치를 알려 주지 않는 컴포지터에서는 화면 좌표로 찾을 수 없습니다.

### `desktop_inspect {ref, fullText?}`

ref 하나의 현재 상태를 트리를 다시 읽지 않고 자세히 돌려줍니다. 결과는 `ref`, `window`, `role`, `name`, `value`, `states`, `actions`, `frame`(화면 위치와 크기), `attributes`(플랫폼의 추가 속성), `parent`(부모의 `ref`, `role`, `name`), `children`(자식 수)입니다. 값과 위치, 부모는 있을 때만 나오고, 비밀번호 필드의 값은 나오지 않습니다. `fullText: true`이면 `value`에 줄이지 않은 전체 글자를 담습니다. 비밀번호 필드에 쓰면 `secure_field` 오류가 납니다.

### `desktop_menu {window | app, path?}`

메뉴 막대의 명령을 메뉴를 열지 않고 나열합니다. `path`가 없으면 최상위 메뉴를, `["파일", "내보내기"]`처럼 주면 그 아래 항목을 150개까지 돌려줍니다.

```json
{"items":[{"path":["파일","저장"],"enabled":true},{"path":["파일","내보내기"],"enabled":true,"submenu":true}]}
```

선택 표시가 있는 항목에는 `checked`가, macOS에서 단축키가 있는 항목에는 `shortcut`이 붙습니다. Linux에서는 접근성 메뉴 막대가 없으면 앱이 D-Bus로 내보낸 메뉴(KDE의 dbusmenu, GTK)를 읽습니다. 둘 다 없는 창에서는 `no_menu` 오류가 납니다. 찾은 명령은 `desktop_run`의 `menu` 단계로 실행합니다.

macOS에서는 메뉴를 읽는 동안 입력 잠금을 쓰고 대상 창을 그 앱 안의 키 창으로 만듭니다. 사용자의 맨 앞 앱은 바꾸지 않습니다. 최소화한 창의 메뉴는 읽지 못합니다.

### `desktop_apps {query?, runningOnly?, limit?}`

설치된 앱을 나열합니다. 창이 없는 앱도 나옵니다. `query`는 앱 이름이나 id에 포함된 글자이고, `runningOnly: true`이면 실행 중인 앱만 돌려줍니다. `limit`의 기본값은 50입니다. 결과는 `{"apps": [{"id", "name", "path", "running", "pid"?}]}`이며, 안전 정책이 거절하는 앱은 뺍니다.

### `desktop_open {app?, item?, reveal?, activate?, private?, waitMs?}`

앱을 실행하거나 파일·URL을 엽니다. `app`과 `item` 중 하나는 있어야 합니다.

| 인자 | 설명 |
| --- | --- |
| `app` | 앱의 id나 절대 경로, 이름, 이름의 일부 순서로 찾습니다. macOS에서는 설치 목록에 없는 `.app` 번들도 절대 경로로 열 수 있습니다. 이름의 일부는 앱 하나에만 맞아야 합니다. `item`과 함께 주면 그 앱으로 엽니다. |
| `item` | 절대 경로, `~/`로 시작하는 경로 또는 URL입니다. 상대 경로는 받지 않습니다. |
| `reveal` | `true`이면 `item`을 여는 대신 파일 관리자에서 보여 줍니다. `app`과 함께 쓸 수 없습니다. |
| `activate` | `true`이면 앱을 앞으로 가져옵니다. 기본값은 `false`입니다. Wayland에서는 컴포지터가 포커스를 정하므로 앞으로 온다고 보장하지 못하며, 결과의 `note`에 그 사실을 적습니다. |
| `private` | `true`이면 `app`을 비공개 데스크톱에서 엽니다. Linux에서만 쓸 수 있고, `app`이 있어야 하며 `reveal`과 함께 쓸 수 없습니다. 아래 「비공개 데스크톱(Linux)」을 참고하세요. |
| `waitMs` | 새 창을 기다리는 최대 시간입니다. 기본값은 3000이고 10000까지 쓸 수 있습니다. |

결과의 `windows`에는 새로 나타난 창이 들어 있고, 새 창이 없으면 그 앱의 기존 창이 들어 있습니다. 창마다 `new`가 새 창인지(`true`, `false`)를 알려 주며, 기존 창의 제목이 바뀌었으면 `titleChanged: true`가 붙습니다. 앱을 찾지 못하면 `app_not_found`, 둘 이상이 맞으면 `ambiguous_app`, 안전 정책이 거절하는 앱이면 `forbidden_app` 오류를 돌려줍니다. 앱을 종료하는 도구는 없습니다.

### `desktop_clipboard {action, format?, text?, html?, window?, private?}`

데스크톱 클립보드의 글자나 HTML을 읽거나 씁니다.

- `action: "read"`는 `format`이 `"text"`(기본값)이면 `{"text": …}`를, `"html"`이면 `{"html": …}`을 돌려주며 그 형식이 없으면 `null`입니다.
- `action: "write"`는 `text`를 쓰고 `{"written": true}`를 돌려줍니다. `html`을 함께 주면 서식 있는 내용도 같이 씁니다. `text`는 항상 있어야 하고, `format`은 쓸 수 없습니다.
- `window`는 그 창이 있는 데스크톱의 클립보드를 고르고, `private: true`는 창 id 없이 비공개 데스크톱의 클립보드를 고릅니다. 둘은 함께 쓸 수 없습니다.

쓰면 그 데스크톱의 클립보드에 있던 내용이 사라지며, 서버는 이전 내용을 되돌리지 않습니다. Wayland에서는 컴포지터가 `ext-data-control-v1`이나 `wlr-data-control` 프로토콜을 지원해야 합니다.

### `desktop_run {window | app | display, items | plan, vars?, saveAs?, settleMs?, stopOnMismatch?, unordered?, observe?, showCursor?, waitForIdleMs?, idleTimeoutMs?}`

계획 전체를 서버 안에서 실행합니다. 대상은 `window`, `app`, `display` 중 정확히 하나로 지정합니다. 둘 이상 주거나 모두 생략하면 아무것도 실행하지 않고 `invalid_arguments`를 돌려줍니다.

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
| `display` | `desktop_info`가 돌려준 화면 id, `active`, `all` 중 하나입니다. `active`는 포커스가 있는 창의 화면이고, 그런 창이 없으면 주 화면입니다. `all`은 모든 화면을 합친 영역입니다. 아래 「화면을 대상으로 하는 계획」을 참고하세요. |
| `items[].id` | 실패 보고에 그대로 돌려줍니다. 생략하면 항목의 순번입니다. |
| `items[].steps` | 순서대로 실행할 단계입니다. 아래 표를 참고하세요. |
| `items[].expect` | 단계를 모두 마친 뒤 확인할 조건입니다. |
| `vars` | 계획에서 `${이름}`으로 쓸 값입니다(예: `{"note": "7월"}`). 값은 글자, 숫자, 불리언이나 한 단계 객체입니다. `unordered`와는 함께 쓸 수 없습니다. |
| `saveAs` | 모든 항목이 성공하면 이 이름으로 계획을 저장합니다. |
| `plan` | `items` 대신 저장한 계획을 이름으로 실행합니다. |
| `settleMs` | `expect`가 참이 될 때까지 기다리는 최대 시간입니다. 기본값은 1000 ms이고 60000 ms까지 쓸 수 있으며, 10 ms 간격으로 다시 읽습니다. |
| `stopOnMismatch` | `true`이면 처음 실패한 항목에서 멈춥니다. 기본값은 `false`입니다. `unordered`와 함께 쓰면 새 항목을 시작하지 않을 뿐, 이미 시작한 항목은 끝까지 실행될 수 있습니다. |
| `unordered` | `true`이면 서로 독립인 항목을 최대 12개까지 동시에 실행합니다. 항목 안에서는 단계와 `expect`의 순서를 지킵니다. 대상은 `window`나 `app`이어야 하고 단계는 `menu`가 없는 접근성 `press`와 `setValue`만 쓸 수 있으며, 변수와 `optional: true`는 쓸 수 없습니다. 어기면 `invalid_arguments`입니다. 실패는 항목 순서로 보고합니다. 기본값은 `false`입니다. |
| `observe` | 계획이 끝난 뒤 마지막 창을 읽어 결과의 `observation`에 글자로 담습니다. `true`는 전체 트리를, `"diff"`는 직전 관찰과의 차이를 돌려줍니다. 실패한 항목이 있어도 읽고, 취소되면 읽지 않습니다. |
| `showCursor` | `true`이면 포인터 단계와 접근성 `press`의 위치에 실제 포인터와 별개인 커서를 보여 줍니다. 클릭은 이 커서를 통과하고, 서버가 찍는 이미지에는 나오지 않습니다. 환경 변수 `A11Y_AUTOPILOT_CURSOR=1`로 항상 켤 수 있습니다. 기본값은 `false`입니다. 모양과 동작은 아래 `desktop_annotate`의 「커서 표시」를 참고하세요. |
| `waitForIdleMs` | 점유를 시작하기 전에 사용자의 입력이 이 시간 동안 없었는지 확인합니다. 기본값은 0(기다리지 않음)이고 60000까지 쓸 수 있습니다. 아래 「점유의 시작과 종료」를 참고하세요. |
| `idleTimeoutMs` | `waitForIdleMs`의 조건을 기다리는 최대 시간입니다. 기본값은 30000이고 60000까지 쓸 수 있습니다. |

#### 계획 저장과 재실행

`desktop_run`과 `browser_run`으로 반복하는 작업은 계획을 한 번 저장해 두고 이름으로 실행합니다. 모델이 창이나 탭을 관찰하고 계획을 다시 작성할 필요가 없습니다.

```json
{"app": "정산", "vars": {"note": "6월"}, "saveAs": "월말 정산", "items": [
  {"steps": [{"op": "if", "when": {"target": {"role": "checkbox", "name": "마감"}, "state": "unchecked"},
              "then": [{"op": "press", "target": {"role": "checkbox", "name": "마감"}}]},
             {"op": "setValue", "target": {"name": "메모"}, "value": "${note}"}],
   "expect": {"target": {"name": "메모"}, "equals": "${note}"}}
]}
```

```json
{"plan": "월말 정산", "vars": {"note": "7월"}}
```

모델 없이 터미널, 단축키나 예약 작업에서도 실행할 수 있습니다.

```sh
a11y-autopilot run "월말 정산" note=7월      # 결과를 JSON으로 출력합니다. 모든 항목이 성공했을 때만 종료 상태가 0입니다
a11y-autopilot plans                         # 저장한 계획과 변수의 기본값
a11y-autopilot plans delete "월말 정산"
```

- 저장되면 결과에 `saved`가, 저장되지 않으면 `notSaved`에 이유가 나옵니다. 저장하지 못해도 계획 자체는 실행합니다. 같은 이름의 계획은 새 계획으로 바뀝니다.
- 다른 프로세스에서도 실행할 수 있도록 데스크톱 계획의 `window`는 앱 이름으로, 브라우저 계획의 `tab`은 페이지 주소로 바꾸어 저장합니다. `ref`는 해당 역할과 이름을 가진 요소가 하나뿐일 때만 바꾸어 저장합니다. 데스크톱에서는 스크린샷 좌표를 쓰거나 비공개 데스크톱에서 실행한 계획도 저장하지 않습니다.
- `vars`에 준 값은 기본값으로 저장됩니다. 실행할 때는 바꿀 변수만 줍니다. 저장한 계획에 없는 변수를 주면 아무것도 실행하지 않고 `invalid_arguments`를 돌려줍니다. 명령줄에서 준 값은 글자로 전달됩니다.
- 저장한 계획은 원래 도구에서 `plan`으로 실행합니다. 명령줄의 `run`은 계획의 종류에 맞는 도구를 알아서 선택합니다. `plan`과 함께 `settleMs` 등을 주면 저장된 값 대신 씁니다. 데스크톱의 `window`나 `app`은 바꿀 수 있지만, 브라우저의 `tab`은 바꿀 수 없습니다. `items`와 `saveAs`는 `plan`과 함께 줄 수 없습니다.
- 재실행도 처음과 같은 안전 장치와 `expect` 검사를 거칩니다. 화면이 바뀌어 요소를 찾지 못하면 그 항목이 실패로 나옵니다.
- 반복할 계획에서 체크박스는 위 예시처럼 `if`로 꺼져 있을 때만 `press`합니다. 조건 없이 `press`하면 이미 켜져 있을 때 꺼집니다. Linux에서는 `setValue`에 `true`를 주어도 되지만 macOS의 AppKit 체크박스는 `setValue`를 받지 않습니다.
- 계획은 `$XDG_DATA_HOME/a11y-autopilot/plans`(기본 `~/.local/share` 아래)에 사용자만 읽을 수 있는 JSON 파일로 저장합니다. 입력한 글자가 그대로 들어가므로 비밀 값이 있는 계획은 저장하지 않습니다. `A11Y_AUTOPILOT_ALLOW_SECURE_INPUT=1`이면 서버가 저장을 거절합니다.
- 데스크톱 계획을 실행할 때 `run`은 명령을 실행한 프로그램의 데스크톱 세션과 권한을 씁니다. macOS에서는 터미널처럼 명령을 실행하는 앱에 손쉬운 사용 권한이 있어야 합니다. 브라우저 계획은 Chrome 확장과 중계 호스트가 연결되어 있으면 MCP 서버가 없어도 실행할 수 있습니다.

접근성으로 하는 단계의 `op`는 다음과 같습니다. 물음표가 붙은 필드는 생략할 수 있습니다. 모든 단계에는 `optional: true`를 붙일 수 있습니다(아래 「분기, 반복과 변수」).

| op | 필드 | 동작 |
| --- | --- | --- |
| `press` | `target`, `menu?` | 기본 동작을 보냅니다(`AXPress`, AT-SPI의 0번 action). 요소의 동작 목록에 기본 동작이 없으면 아무것도 보내지 않고 `action_unsupported`로 실패합니다. Chrome의 웹 요소처럼 동작이 없는데도 성공으로 답하고 아무 일도 하지 않는 요소를 걸러 내려는 검사입니다. `detail`에 가능한 동작과 `click` 안내를 적습니다. 메뉴를 여는 컨트롤은 `menu`로 항목까지 고릅니다. |
| `perform` | `target`, `action`, `menu?` | 이름으로 고른 동작을 보냅니다. `AX` 접두어는 생략할 수 있습니다. |
| `setValue` | `target`, `value` | 값을 설정하고 다시 읽어 확인합니다. 반영되지 않았으면 실패합니다. 문자열, 숫자, 불리언을 받으며 체크박스는 불리언으로, 콤보 상자와 팝업은 옵션의 정확한 이름으로 맞춥니다. macOS의 날짜 컨트롤은 `YYYY-MM-DD` 또는 `YYYY-MM-DDTHH:MM[:SS]`를 받고, 뒤쪽 형식의 끝에는 `Z`나 `±HH:MM`을 붙일 수 있습니다. |
| `insertText` | `target`, `text`, `at?` | 편집 가능한 텍스트 요소에 글자를 넣습니다. `at`은 `"end"`(끝에 덧붙임, 기본값) 또는 `"selection"`(선택한 부분을 바꿈)입니다. 내용 전체를 바꾸려면 `setValue`를 씁니다. |
| `selectText` | `target`, 선택 범위, `place?` | 텍스트의 일부를 선택합니다. 범위는 `text`(같은 글자가 여럿이면 앞뒤 글자인 `prefix`, `suffix`로 구분), `start`와 `end`(글자 위치), `all: true` 중 하나로 정합니다. `place`가 `"before"`나 `"after"`이면 선택하지 않고 그 앞이나 뒤에 캐럿을 둡니다. 기본값은 `"select"`입니다. |
| `focus` | `target` | 요소에 포커스를 줍니다. |
| `menu` | `path` | 메뉴 막대의 명령을 메뉴를 열지 않고 실행합니다(예: `["파일", "저장"]`). |
| `window` | `title?` 또는 `titlePattern?`, `app?`, `timeoutMs?` | 조건에 맞는 창이 정확히 하나가 될 때까지 기다린 뒤, 이후 단계와 항목을 그 창에서 실행합니다. `title`, `titlePattern`, `app` 중 하나는 있어야 하고 `title`과 `titlePattern`은 함께 쓸 수 없습니다. 대화상자나 새 창으로 넘어갈 때 씁니다. |
| `read` | `target`, `as?` | 요소의 값을 읽어 결과의 `reads`에 담습니다. 이름은 `as`이고, 생략하면 항목의 `id`입니다(이미 쓴 이름이면 `<id>.<단계>`). `as`를 주면 그 이름의 변수로도 쓸 수 있습니다. |
| `wait` | `ms` 또는 `until`, `timeoutMs?` | `ms`만큼 멈추거나, `until`(아래 `expect`와 같은 형식)이 참이 될 때까지 기다립니다. `timeoutMs`의 기본값은 `settleMs`이고, 한 번에 60초까지 쓸 수 있습니다. |
| `if`, `repeat`, `forEach`, `set` | 아래 「분기, 반복과 변수」 참고 | 조건에 따라 단계를 고르거나, 단계를 반복하거나, 값을 변수에 담습니다. |

키보드·포인터 입력을 합성하는 단계의 `op`는 다음과 같습니다. `activate`, `bringHere`, `gesture`에는 `takeover: true`가, 나머지 단계에는 `background: true`나 `takeover: true`가 있어야 합니다(아래 「합성 입력」).

| op | 필드 | 동작 |
| --- | --- | --- |
| `click` | `target` 또는 `at`, `button?`, `count?`, `modifiers?`, `keys?`, `holdMs?`, `menu?` | 요소나 스크린샷 좌표를 클릭합니다. `button`은 `left`(기본값), `right`, `middle`이고 `count`는 1~3입니다. `modifiers`와 `keys`는 클릭하는 동안 누르고 있을 수정 키와 키의 배열입니다. `holdMs`는 단추를 누르고 있을 시간이며 100000까지이고 `count`가 1일 때만 쓸 수 있습니다. |
| `move` | `target` 또는 `at` | 포인터를 옮깁니다. 마우스를 올려야 나타나는 화면에 씁니다. |
| `drag` | `from`과 `to` 또는 `path`, `button?`, `modifiers?`, `keys?`, `durationMs?` | 끌어다 놓습니다. `from`, `to`와 `path`(2개 이상)의 각 점은 `{"x", "y", "frame"?}` 좌표나 대상 객체입니다. `durationMs`는 60000까지입니다. 생략하면 X11은 약 150 ms, KWin은 약 300 ms, macOS는 이동에 최소 300 ms를 쓰고 놓기 전에 50 ms를 기다립니다. 더 짧게 주면 앱이 끌어다 놓기를 받지 못할 수 있습니다. |
| `scroll` | `target` 또는 `at`, `dx?`, `dy?`, `modifiers?` | 픽셀 단위로 스크롤합니다. `dx`는 양수가 오른쪽, `dy`는 양수가 아래쪽이고 둘 중 하나는 0이 아니어야 합니다. Linux에서는 100픽셀을 휠 한 칸으로 바꾸며 최소 한 칸을 보냅니다. |
| `key` | `key` 또는 `keys`, `target?`, `holdMs?` | 키 조합을 보냅니다(예: `return`, `escape`, `cmd+shift+g`, `ctrl+a`). `keys`에 배열을 주면(예: `["w", "d"]`) 적은 순서대로 눌러 `holdMs` 동안 함께 누르고 있다가 역순으로 뗍니다. `holdMs`는 100000까지입니다. |
| `type` | `text`, `target?` | 글자를 키보드 이벤트로 입력합니다. 줄바꿈과 탭도 되며 한 단계에 10000자까지입니다. 한글을 입력할 수 있는 환경은 위 「지원 범위」를 참고하세요. |
| `paste` | `content`, `format`, `target?` | 글자나 서식 있는 내용을 클립보드로 붙여 넣고 원래 클립보드를 되돌립니다. 아래 「붙여넣기」를 참고하세요. |
| `gesture` | `steps`, `takeover: true` | 키와 단추를 누른 채 여러 동작을 이어서 합니다. 아래 「제스처」를 참고하세요. |
| `activate` | `takeover: true` | 창을 앞으로 가져오고, 실행이 끝나도 앞에 있던 앱으로 되돌리지 않습니다. |
| `bringHere` | `takeover: true` | 창을 지금 보이는 가상 데스크톱(macOS는 Space)으로 옮깁니다. 창을 활성화하지 않고 배너도 띄우지 않습니다. 옮긴 뒤에는 이전 frame을 쓸 수 없으므로 스크린샷을 다시 찍습니다. X11과 KWin에서 쓸 수 있습니다. macOS는 시험한 27.2에서 WindowServer가 다른 앱의 창을 옮기지 않아 `action_unsupported`로 실패하며, `activate`로 그 창의 Space로 가라고 안내합니다. KWin이 아닌 Wayland 컴포지터에서는 쓸 수 없습니다. |

- `key`, `type`, `paste`는 `target`이 없으면 키보드 포커스가 있는 곳으로 갑니다. `target`이 있으면 비밀번호 필드가 아닌지 확인하고 포커스를 준 뒤, 포커스가 실제로 옮겨 갔을 때만 입력합니다. 옮겨 가지 않으면 아무것도 보내지 않고 `focus_failed`로 실패합니다.
- `click`, `press`, `perform`의 `menu`는 그 동작이 연 메뉴에서 고를 항목의 경로입니다. 예를 들어 오른쪽 클릭에 `"menu": ["이름 바꾸기"]`를 붙이면 컨텍스트 메뉴의 항목까지 한 단계로 누릅니다. 메뉴가 2초 안에 열리지 않으면 `no_menu`로 실패하고, 항목을 고르지 못하면 열린 메뉴를 닫습니다. `press`와 `perform`은 `menu`가 있을 때만 `background`나 `takeover`를 함께 받으며, 메뉴를 닫는 Escape를 보내는 데 씁니다.
- 메뉴 경로의 글자는 대소문자까지 같은 항목을 먼저 고르고, 없으면 대소문자를 무시합니다. 끝의 `…`나 `...`는 무시합니다.

대상(`target`)은 `{"ref": "e12"}`이거나 다음 필드를 조합한 객체입니다.

| 필드 | 의미 |
| --- | --- |
| `role` | 역할입니다. |
| `name` | 이름이며 정확히 일치해야 합니다. |
| `contains` | 이름에 포함된 글자이며 대소문자를 구분하지 않습니다. |
| `value` | 값이며 정확히 일치해야 합니다. |
| `nth` | 맞는 요소 가운데 문서 순서로 몇 번째인지 0부터 셉니다. |

`nth`가 없는데 여러 요소가 맞으면 `ambiguous` 오류입니다. 편의상 `"target": "e12"`나 단계에 `ref`, `role`, `name`, `contains`, `nth`를 직접 쓰는 형태도 받습니다. `value`는 `target` 객체 안에만 쓸 수 있습니다. `{role, name}` 대상은 실행을 시작한 뒤 처음 쓸 때 창을 한 번만 훑어서 찾고, 찾지 못하면 한 번 더 훑습니다. Linux의 GTK 3 앱에서는 앞선 호출에서 읽은 요소 목록을 다시 써서 창을 훑지 않습니다(아래 「Linux」 참고).

`forEach`로 찾은 요소는 `{"var": "이름"}`으로 지정합니다.

`expect`는 `target`과 다음 중 하나로 이루어집니다.

| 조건 | 의미 |
| --- | --- |
| `equals` (별칭 `value`) | 요소의 값이 이 글자와 정확히 같아야 합니다. |
| `pattern` | 요소의 값이 이 정규식에 맞아야 합니다(앵커가 없으면 일부만 맞아도 됩니다). |
| `state` | `checked`, `unchecked`, `selected`, `unselected`, `enabled`, `disabled`, `focused`, `unfocused`, `exists`, `gone` 중 하나입니다. `exists`와 `gone`은 요소가 있는지 없는지를 확인합니다. |

창이 나타나거나 닫혔는지는 `target` 대신 `window`로 확인합니다. 예: `{"window": {"title": "저장"}, "state": "gone"}`. `window`에는 `title`, `titlePattern`, `app` 중 하나 이상을 주고(`title`과 `titlePattern`은 함께 쓸 수 없습니다), `state`는 `exists`나 `gone`이어야 합니다.

결과는 실패한 항목만 담습니다.

```json
{"window": "w1", "done": 9, "total": 10, "ms": 512,
 "failures": [{"id": "137x4", "reason": "expect_mismatch", "expected": "548", "actual": "547"}]}
```

`window`는 계획이 끝난 창의 id입니다. `window` 단계로 창을 옮겼으면 옮긴 창입니다. `display`로 시작해 창에 들어가지 않은 계획은 `window` 대신 `display`가 들어 있습니다. `read` 단계가 읽은 값은 `reads`에 이름별로 들어 있습니다. `observe`를 주었는데 창을 읽지 못했으면 실행 결과는 그대로 두고 `observationError`에 `error`와 `message`를 담습니다. `done`은 단계를 모두 실행했고 조건도 참이었던 항목의 수입니다. 실패 항목은 항상 `id`와 `reason`을 담고, 단계에서 실패했으면 `step`(0부터 센 단계 번호. 본문 안의 단계이면 아래 「분기, 반복과 변수」의 배열)과 `op`를, 조건이 맞지 않았으면 `expected`와 `actual`을, 설명이 필요하면 `detail`을 더합니다. 중간에 멈추면 아직 실행하지 않은 항목의 수가 `notRun`에 나옵니다.

| 실패 사유 | 의미 |
| --- | --- |
| `stale_ref` | 동작 직전에 읽은 역할이나 이름이 ref를 읽었을 때와 달라졌거나, 요소가 사라졌습니다. 아무것도 보내지 않습니다. macOS에서는 역할이나 이름이 바뀐 요소의 새 ref 또는 하나뿐인 대체 후보의 ref를 `detail`에 적을 수 있으며, 맞는 요소인지 확인한 뒤 씁니다. |
| `not_found`, `ambiguous` | `{role, name}`에 맞는 요소가 없거나 둘 이상입니다. |
| `tree_truncated` | `value`나 `nth`로 찾거나 요소가 있는지 확인하는데 창의 요소가 4000개를 넘어 전부 읽지 못했습니다. |
| `unknown_ref`, `wrong_window` | 모르는 ref이거나 다른 창에서 읽은 ref입니다. `at`에 다른 창의 frame을 써도 `wrong_window`입니다. |
| `disabled` | 비활성 요소입니다. 누르지 않습니다. |
| `window_unavailable` | 최소화한 창의 요소입니다. 동작을 보내지 않습니다. |
| `secure_field` | 비밀번호 필드입니다. 값을 읽지도 쓰지도 않습니다. |
| `action_unsupported` | 요소가 그 동작을 지원하지 않습니다(`press`는 기본 동작이 없는 경우). 아무것도 보내지 않으며, 가능한 동작을 `detail`에 적습니다. |
| `focus_failed` | `key`나 `type`의 `target`으로 포커스가 옮겨 가지 않았습니다. 아무것도 보내지 않습니다. |
| `invalid_range` | `selectText`의 글자를 찾지 못했거나 `start`와 `end`가 텍스트의 범위를 벗어났습니다. |
| `no_menu`, `not_a_command` | 메뉴 막대가 없거나 메뉴가 열리지 않았습니다. 또는 경로의 마지막 항목이 명령이 아니라 하위 메뉴입니다. |
| `no_window`, `ambiguous_window`, `forbidden_app` | `window` 단계의 조건에 맞는 창이 제한 시간까지 없거나 둘 이상이거나, 안전 정책이 거절하는 앱의 창입니다. |
| `repeat_limit`, `step_limit` | `repeat`가 `maxTimes`번 안에 끝나지 않았거나, 계획이 단계를 10,000개 넘게 실행했습니다. `step_limit`이면 계획 전체를 멈춥니다. |
| `no_capture`, `unknown_variable`, `invalid_variable_value` | `set`의 정규식이 값에 맞지 않았거나, 실행 중에 변수의 값이 없거나, 변수를 넣은 결과가 그 필드의 형식에 맞지 않습니다. |
| `no_frame`, `unknown_frame`, `outside_frame`, `no_coordinates`, `stale_frame` | `at` 좌표를 쓸 수 없습니다. 아래 「스크린샷 좌표」를 참고하세요. |
| `expect_mismatch`, `wait_timeout` | `settleMs`(또는 `timeoutMs`) 안에 조건이 참이 되지 않았습니다. 마지막으로 읽은 값이 `actual`입니다. |
| `app_busy`, `backend_error`, `permission_denied` | 앱이 응답하지 않았거나 접근성 호출이 실패했거나 권한이 없습니다. |
| `background_unavailable` | 그 입력은 대상 창에만 전달할 수 없습니다. 아무것도 보내지 않습니다. 아래 「합성 입력」을 참고하세요. |
| `takeover_refused` | 서버의 입력 정책이 점유를 금지합니다. 아무것도 보내지 않습니다. 아래 「서버의 입력 정책」을 참고하세요. |
| `user_active`, `user_activity_unavailable`, `window_gone` | `waitForIdleMs`를 기다리는 동안 사용자가 입력을 멈추지 않았거나, 사용자의 입력을 확인할 수 없는 환경이거나, 대상 창이 사라졌습니다. 점유를 시작하지 않습니다. 앞의 두 사유이면 남은 항목도 실행하지 않고 `notRun`에 셉니다. |
| `paste_uncertain` | 붙여넣기를 보냈을 수 있지만 앱이 클립보드를 읽었는지 확인하지 못했습니다. 다시 보내지 말고 결과를 확인합니다. |
| `banner_failed`, `activation_failed`, `secure_input`, `focus_lost`, `obstructed`, `occluded`, `offscreen`, `input_failed` | 합성 입력 단계가 실패했습니다. 아래 「합성 입력」을 참고하세요. (`secure_field`는 합성 입력에서는 키보드 포커스가 비밀번호 필드에 있는 경우입니다.) |

`app`으로 창을 고르지 못하거나 계획을 시작할 수 없으면 아무것도 실행하지 않고 도구 오류를 돌려줍니다.

| 오류 | 의미 |
| --- | --- |
| `invalid_arguments` | 대상을 둘 이상 주었거나 모두 생략했거나, 계획의 형식이 맞지 않습니다. 빈 문자열도 거절합니다. |
| `no_window` | `app`에 맞는 창이 없습니다. 메시지에 열려 있는 창의 id, 제목, 앱 이름이 12개까지 들어 있으므로 `desktop_windows`를 부르지 않고 바로 고쳐서 호출할 수 있습니다. |
| `unknown_plan` | `plan`에 맞는 저장된 계획이 없습니다. 메시지에 저장된 계획의 이름이 들어 있습니다. |
| `ambiguous_window` | `app`에 맞는 창이 둘 이상입니다. 메시지에 후보 창의 id와 제목이 들어 있으므로, 그 id를 `window`로 주고 다시 호출합니다. 예: `app 'Calculator' matches 2 windows: w1 "Calculator" (Calculator), w3 "Scientific" (Calculator); nothing was run, call again with window set to one of these ids`. |
| `forbidden_app` | `app`이 안전 정책이 거절하는 앱입니다. |
| `unknown_display`, `no_display` | `display`에 맞는 화면이 없습니다. |
| `takeover_unavailable` | 계획에 `takeover`로만 보낼 수 있는 단계가 있는데 이 세션은 점유를 할 수 없습니다(가상 입력 프로토콜도 RemoteDesktop 포털도 없는 Wayland 컴포지터, 디스플레이 없음, XTEST 확장이 없는 X 서버, macOS 권한 없음). 계획의 어떤 항목도 실행하기 전에 거절합니다. GNOME처럼 창의 위치를 알 수 없는 환경에서 창을 대상으로 점유하면 그 단계가 같은 사유로 실패하므로 `display`를 대상으로 지정합니다. |
| `gesture_active` | `desktop_gesture`가 입력을 누르고 있는 동안에는 입력을 보내는 계획을 실행하지 않습니다. |

실행이 중간에 멈추면 결과에 `stopped`가 붙고 도구 결과가 오류(`isError`)로 표시됩니다.

| `stopped.reason` | 의미 |
| --- | --- |
| `cancelled` | 클라이언트가 `notifications/cancelled`를 보냈습니다. 다음 단계를 보내기 전에 멈춥니다. 취소된 요청에는 MCP 규약대로 응답하지 않습니다. |
| `user_intervened` | macOS와 Linux X11에서 대상 앱이 맨 앞에 있는 동안 사용자가 키를 누르거나 클릭했습니다. 점유 중에는 대상 앱이 항상 맨 앞이므로 사용자의 키 하나, 클릭 하나가 멈춥니다. Wayland에서는 점유 중에 사용자의 입력을 감지했습니다(아래 「중단」). 서버 자신이 보낸 합성 입력은 세지 않습니다. |
| `user_abort` | macOS와 Linux X11에서 Esc를 1초 안에 두 번 눌렀습니다. 어느 앱에서든 멈춥니다. 점유 중에는 첫 번째 Esc가 먼저 `user_intervened`로 멈추는 경우가 많습니다. |
| `input_busy` | 다른 프로세스가 입력 잠금을 5초 넘게 쥐고 있어서 아무것도 실행하지 않았습니다. |

macOS와 X11에서 입력 감시를 만들 수 없으면(권한이나 XInput2 확장 없음) 실행은 하되 결과의 `warnings`에 이유를 적습니다. macOS에서는 화면 잠금, 화면 절전, 보안 입력 상태도 `warnings`에 적을 수 있습니다.

**화면을 대상으로 하는 계획**

`display`를 주면 창을 정하지 않고 화면의 스크린샷 좌표로 조작합니다. 창 목록에 없는 데스크톱 요소를 누른 뒤 새로 열린 창으로 넘어갈 때, 그리고 GNOME처럼 창을 직접 점유할 수 없는 환경에서 씁니다. `window` 단계로 창에 들어가기 전에는 `at`을 쓰는 `click`, `move`, `drag`, `scroll`, `target`이 없는 `key`, `type`, `paste`, `wait`(`ms`나 창 조건), `window`와, 요소를 쓰지 않는 `if`, `repeat`, `forEach`, `set`만 쓸 수 있습니다. 합성 입력은 `takeover: true`로만 보내며 계획 전체에 `background`를 쓸 수 없습니다.

`display: "all"`은 `desktop_screenshot {"display": "all"}`로 받은 frame과 함께 씁니다. 화면이 없는 빈 곳에 입력하면 `offscreen`이고, 화면 배치가 바뀌었으면 `stale_frame`입니다.

**분기, 반복과 변수**

화면의 상태에 따라 달라지는 작업을 모델이 다시 판단하지 않고 한 계획으로 실행할 때 씁니다.

| op | 필드 | 동작 |
| --- | --- | --- |
| `if` | `when`, `then`, `else?`, `timeoutMs?` | `when`(`expect`와 같은 형식)이 참이면 `then`의 단계를, 거짓이면 `else`의 단계를 실행합니다. `timeoutMs`를 주면 그 시간 안에 참이 되기를 기다리고, 생략하면 한 번만 확인합니다. |
| `repeat` | `steps`와, `times`·`until`·`whilst` 중 하나, `maxTimes?` | `times`(1~1000)번 반복하거나, `until`이 참이 될 때까지 또는 `whilst`가 참인 동안 반복합니다. `until`은 단계를 실행한 뒤에, `whilst`는 실행하기 전에 확인합니다. `maxTimes`는 `until`과 `whilst`의 반복 한도이며 기본값은 100, 최댓값은 1000입니다. |
| `forEach` | `in`, `as`, `steps` | 목록의 값마다 단계를 실행합니다. `in`은 값이나 평평한 객체의 배열이거나, 창에서 요소를 찾는 `{"find": {role?, name?, contains?, value?}, "limit"?}`입니다. `as`는 각 값의 변수 이름입니다. |
| `set` | `as`와, `value` 또는 `target`, `pattern?` | 값을 변수에 담습니다. `target`을 주면 요소의 값을 담고, `pattern`까지 주면 정규식의 첫 번째 캡처 그룹만 담습니다. `read`와 달리 결과의 `reads`에는 넣지 않습니다. |

예를 들어 다음 계획은 「나중에」 단추가 있으면 누르고, 이름에 「보관」이 들어간 체크박스를 20개까지 켜고, 「다음」 단추를 누를 수 있는 동안 계속 누릅니다.

```json
{
  "app": "메일",
  "items": [
    {"id": "select-all", "steps": [
      {"op": "if", "when": {"target": {"role": "button", "name": "나중에"}, "state": "exists"},
       "then": [{"op": "press", "target": {"role": "button", "name": "나중에"}}]},
      {"op": "forEach", "in": {"find": {"role": "checkbox", "contains": "보관"}, "limit": 20}, "as": "row",
       "steps": [{"op": "setValue", "target": {"var": "row"}, "value": true}]},
      {"op": "repeat", "whilst": {"target": {"role": "button", "name": "다음"}, "state": "enabled"}, "maxTimes": 20,
       "steps": [{"op": "press", "target": {"role": "button", "name": "다음"}}]}
    ]}
  ]
}
```

다음 계획은 화면의 글자에서 주문 번호만 뽑아 검색란에 넣습니다.

```json
{
  "window": "w1",
  "items": [
    {"id": "order", "steps": [
      {"op": "set", "as": "order", "target": {"role": "statictext", "contains": "주문"}, "pattern": "주문 번호 ([0-9]+)"},
      {"op": "setValue", "target": {"role": "textfield", "name": "검색"}, "value": "${order}"}
    ], "expect": {"target": {"role": "textfield", "name": "검색"}, "pattern": "^${order}$"}}
  ]
}
```

- 조건의 대상 요소가 없으면 거짓이고, `gone`만 참입니다. 맞는 요소가 둘 이상이거나 창을 끝까지 읽지 못했으면 어느 쪽도 실행하지 않고 실패합니다.
- `forEach`의 `find`는 실행하기 전에 한 번만 찾아 목록을 고정합니다. `limit`은 10,000까지입니다. 요소는 `{"var": "row"}`로 지정하고, 이름과 역할은 `${row.name}`, `${row.role}`, 값은 `${row.value}`로 씁니다. 동작 직전에 창과 역할, 이름을 다시 확인하며, 바뀌었으면 다른 요소로 바꾸지 않고 `stale_ref`로 실패합니다.
- 변수는 `${이름}`이나 `${이름.필드}`로 씁니다. 이름은 영문자, 숫자, 밑줄로 짓습니다. 대상의 `name`·`contains`·`value`, 단계의 `text`·`value`·`content`·`key`·`pattern`, 메뉴 `path`, 창의 `title`·`titlePattern`, 조건의 `equals`·`pattern`에 쓸 수 있고, `keys` 배열에는 쓸 수 없습니다. 정규식 안에 넣은 값은 일반 글자로 다룹니다. `${`를 글자 그대로 쓰려면 `$${`로 적습니다.
- 앞에서 정의하지 않은 이름을 쓰면 계획을 실행하지 않고 `invalid_arguments`로 거절합니다. 실행되지 않은 분기에서만 정의된 변수처럼 실행 중에 값이 없으면 그 단계가 `unknown_variable`로 실패합니다.
- `optional: true`인 단계가 실패하면 이어서 실행하고, 결과의 `skipped`에 `{"id", "step", "reason"}`으로 남깁니다. 입력이나 동작을 보내지 않은 것이 확실한 실패(`not_found`, `wait_timeout`, `disabled`, `stale_ref`, `background_unavailable` 등)만 건너뜁니다. 비밀번호 필드와 금지 앱의 거절, 취소와 사용자 개입, `input_failed`, `step_limit`은 건너뛰지 않습니다.
- 본문은 8단계까지 중첩할 수 있고, 한 계획이 실제로 실행하는 단계는 `if`와 반복 자신을 포함해 10,000개까지입니다. 반복할 때마다 취소와 사용자 개입을 확인합니다.
- 본문 안의 단계가 실패하면 `step`은 `[2, "steps", 4, 0]`이나 `[0, "then", 1]` 같은 배열입니다. 앞의 것은 2번 단계의 다섯 번째 반복에서 첫 번째 단계를 뜻합니다. 번호는 모두 0부터 셉니다.

**제스처**

`gesture` 단계는 창 하나에서 단추와 키를 누른 채 이동, 스크롤, 화면 캡처를 이어서 합니다. 끌고 가는 도중에 나타나는 표시를 확인하거나, 수정 키를 누르고 끌거나, 방향을 바꿔 끌 때 씁니다. 입력 정책과 관계없이 `takeover: true`가 있어야 하고 `background`는 쓸 수 없습니다.

```json
{
  "window": "w1",
  "items": [
    {"id": "draw", "steps": [
      {"op": "gesture", "takeover": true, "steps": [
        {"op": "keyDown", "key": "shift"},
        {"op": "down", "at": {"x": 200, "y": 180, "frame": "f3"}},
        {"op": "move", "at": {"x": 420, "y": 260, "frame": "f3"}, "durationMs": 300},
        {"op": "screenshot", "as": "누른 상태"},
        {"op": "move", "dx": 0, "dy": 80, "durationMs": 150},
        {"op": "up"},
        {"op": "keyUp", "key": "shift"}
      ]}
    ]}
  ]
}
```

| 제스처 op | 필드 | 동작 |
| --- | --- | --- |
| `down`, `up` | `down`은 `at` 또는 `target`, `button?` | 그 자리에서 단추를 누르고, `up`으로 뗍니다. `button`의 기본값은 `left`입니다. |
| `move` | `at` 또는 `target`, 또는 `dx`와 `dy`, `durationMs?` | 포인터를 옮깁니다. `dx`와 `dy`는 마지막 위치에서 움직일 거리(화면 좌표)이며 둘 다 적습니다. 앞에서 위치를 정하지 않았으면 `invalid_gesture`로 실패합니다. |
| `keyDown`, `keyUp` | `key` | 키나 수정 키 하나를 누르거나 뗍니다. `ctrl+a`처럼 조합하지 않고 `ctrl`과 `a`를 따로 누릅니다. |
| `buttonDown`, `buttonUp` | `button` | 지금 위치에서 다른 단추를 누르거나 뗍니다. |
| `scroll` | `at` 또는 `target`과, `dx`·`dy` 또는 `pages` | 스크롤합니다. `pages`는 대상 높이(좌표를 주면 창 높이)를 한 쪽으로 세어 세로로 스크롤합니다. |
| `wait` | `ms` | 누른 채 기다립니다. |
| `screenshot` | `as?` | 누른 채 창을 찍습니다. |

- 한 제스처는 1~128단계이고 120초까지 이어집니다. 끝나거나 실패하거나 중단되면 누르고 있던 키와 단추를 모두 뗍니다.
- 찍은 이미지는 결과에 함께 담기며, `screenshots`에 이미지 순서대로 `frame`, `width`, `height`, `target`과 `as`로 정한 이름을 적습니다.
- 지점이 창 밖이면 `offscreen`입니다.
- macOS, Linux X11, KWin, Umbriel에서 쓸 수 있습니다. 창의 포커스와 사용자의 입력을 확인할 수 없는 그 밖의 Wayland 컴포지터(sway, GNOME 포함)에서는 `takeover_unavailable`입니다. Umbriel에서는 실제 입력을 확인하지 않았습니다.

화면을 보고 다음 동작을 정해야 하면 여러 호출에 걸쳐 누르고 있는 `desktop_gesture`를 씁니다.

**붙여넣기**

`paste` 단계는 `content`(10,000자까지)를 클립보드에 잠깐 넣고 붙여넣기 단축키(macOS는 `cmd+v`, Linux는 `ctrl+v`)를 보낸 뒤, 원래 클립보드를 되돌립니다. `format`은 `text`, `html`, `markdown` 중 하나이며 반드시 지정합니다. `markdown`은 HTML로 바꿔 넣으므로, `html`과 `markdown`은 서식 있는 붙여넣기를 받는 편집기에서만 됩니다.

```json
{"op": "paste", "target": {"role": "textarea", "name": "본문"}, "content": "## 회의록\n- 다음 회의: 금요일", "format": "markdown", "takeover": true}
```

- 원래 클립보드는 이미지와 파일 목록을 포함한 모든 형식을 합계 64 MiB까지 보관합니다. 보관할 수 없는 형식이 있거나, 비밀번호 관리자가 붙이는 숨김·일시 표시가 있으면 붙여 넣지 않고 실패합니다.
- 앱이 약 3초 안에 내용을 읽은 것을 확인하지 못하면 `paste_uncertain`입니다. 늦게 읽는 앱을 위해 복원은 최대 약 30초까지 미루며, 서버가 종료되어도 도우미 프로세스가 복원합니다. 그사이에 사용자가 새로 복사했으면 새 내용을 그대로 두고 `warnings`에 적습니다.
- macOS와 Wayland는 클립보드를 읽은 앱이 대상 앱인지 알려 주지 않습니다. 내용이 들어갔는지는 `expect`로 확인합니다.
- 비밀번호 필드에는 어떤 설정에서도 붙여 넣지 않습니다(`secure_field`).

### 합성 입력: `background`와 `takeover`

접근성으로 할 수 없는 조작(`AXPress`가 없는 웹 요소, 직접 그린 화면, 단축키, 파일 대화상자)을 위해 `click`, `move`, `drag`, `scroll`, `key`, `type`, `paste` 단계가 있습니다. 이 단계들은 입력을 전달하는 방식을 반드시 지정해야 합니다. 지정하지 않으면 계획 전체를 `invalid_arguments`로 거절하고 아무것도 실행하지 않습니다. 서버에 입력 정책을 정한 경우만 예외입니다(아래 「서버의 입력 정책」). 접근성 단계(`press`, `setValue`, `insertText`, `focus`, `perform`, `menu`)로 되는 조작에는 합성 입력을 쓰지 않습니다.

| 지정 | 동작 |
| --- | --- |
| `background: true` | 대상 창에만 입력을 전달합니다. 앞에 있는 앱과 포인터를 그대로 두고 배너도 띄우지 않습니다. 전달할 수 없는 입력은 `background_unavailable`로 실패합니다. |
| `takeover: true` | 대상 앱을 앞으로 가져오고 실제 키보드·포인터 입력을 보냅니다(점유). 실행하는 동안 배너를 띄웁니다. |
| 둘 다 `true` | `background`를 먼저 시도합니다. 아무것도 보내지 않고 `background_unavailable`로 거절된 경우에만 점유로 바꾸고, 그 사실을 `warnings`에 적습니다. 입력이 일부라도 전달된 뒤 실패하면 다시 보내지 않습니다. |

둘 다 지정하면 `background`로 되는 입력은 뒤에서 처리하고 나머지만 점유합니다. 점유하지 않으려면 `background`만 지정하고, Linux에서 `background`로 되지 않는 조작은 앱을 비공개 데스크톱에서 열어 실행합니다.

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

**서버의 입력 정책**

서버를 띄우는 환경의 변수로 이 서버가 보내는 입력의 범위를 정합니다. 계획으로는 바꿀 수 없으므로, 바꾸려면 MCP 클라이언트 설정에서 환경 변수를 고치고 서버를 다시 시작합니다. `A11Y_AUTOPILOT_TAKEOVER`의 값은 다음과 같습니다.

| 값 | 동작 |
| --- | --- |
| 지정하지 않음 | 단계마다 `background`나 `takeover`를 적어야 합니다. 모르는 값도 이와 같습니다. |
| `refuse` | 점유하지 않습니다. 방식을 생략한 단계는 `background`로 보내고, 점유가 필요하면 `takeover_refused`로 실패합니다. `background`만 지정한 입력을 전달할 수 없을 때도 이 사유입니다. `activate`, `bringHere`, `gesture`, `desktop_gesture`, `desktop_control`의 `acquire`, `desktop_open`의 `activate: true`도 거절합니다. |
| `fallback` | 방식을 생략한 단계는 `background`를 먼저 시도하고, 아무것도 보내지 않고 거절된 경우에만 점유합니다. 방식을 적은 단계는 적은 대로 보냅니다. |
| `foreground` | 대상 창에 이미 포커스가 있으면 점유하고, 다른 창이면 `fallback`처럼 `background`를 먼저 시도합니다. 단계에 적은 방식보다 우선합니다. |
| `always` | 항상 점유합니다. 단계에 `background: true`만 적었어도 점유합니다. |

화면(`display`)을 대상으로 하는 계획은 `fallback`, `foreground`, `always`에서 점유로 보냅니다.

`A11Y_AUTOPILOT_ALLOW_SECURE_INPUT=1`을 주면 비밀번호 필드에 글자를 넣을 수 있습니다. 기본으로는 거절합니다.

- `target`으로 비밀번호 필드를 직접 지정한 `type`, `key`, 문자열 `setValue`, `insertText`만 허용합니다. 필드의 값을 읽거나 `expect`로 비교하는 것과 `paste`는 계속 거절합니다.
- 입력한 결과는 플랫폼이 글자 수를 알려 줄 때 길이로만 확인하고, 확인하지 못하면 `warnings`에 적습니다. `type`의 글자에 줄바꿈이나 탭이 있으면 `invalid_step`입니다.
- macOS에서는 보안 입력이 켜져 있어도 합성 입력을 보냅니다. 이때는 사용자의 Esc 두 번을 볼 수 없으므로 `warnings`에 그 사실을 적습니다.
- Linux의 `background` `key`와 `type`은 비밀번호 필드를 다루지 못하므로 `takeover`를 씁니다.
- 비밀번호 관리자와 시스템 보안 창은 이 설정과 관계없이 거절합니다.

**스크린샷 좌표(`at`)**

`at: {"x", "y", "frame"?}`의 `x`와 `y`는 서버가 돌려준 이미지의 픽셀 좌표입니다. `frame`은 이미지와 함께 받은 id(`f3` 등)이고, 생략하면 그 대상의 마지막 전체 스크린샷을 씁니다. 화면 배율이나 이미지를 줄인 비율은 서버가 계산하므로 이미지에서 본 좌표를 그대로 적습니다.

- 스크린샷을 찍은 뒤 창이 움직였으면 좌표도 따라 옮깁니다. 창의 크기가 바뀌었으면 `stale_frame`으로 실패하므로 다시 찍습니다.
- 그 대상의 스크린샷을 찍은 적이 없으면 `no_frame`, 모르는 frame이면 `unknown_frame`, 이미지 밖의 좌표이면 `outside_frame`입니다. 서버는 최근 frame 256개를 기억합니다.
- 화면 위치를 알 수 없는 이미지의 좌표는 쓸 수 없습니다(`no_coordinates`). 이런 이미지는 안내문에 그 사실이 적혀 있습니다.
- 다른 창에서 찍은 frame은 `wrong_window`로 거절하지만, 화면 전체(`display`)를 찍은 frame은 창을 대상으로 하는 계획에도 쓸 수 있습니다.

**background 입력(macOS)**

macOS의 비공개 프레임워크(SkyLight)로 대상 앱의 창에 이벤트를 전달합니다. 필요한 기능이 그 macOS 버전에 없으면 쓸 수 없고, 이때는 `desktop_info`의 `capabilities.background`에 이유가 나옵니다. 다음 입력은 `background_unavailable`로 거절합니다.

- 최소화했거나 숨겼거나 다른 Space에 있는 창, 창 밖의 좌표
- Tk 앱
- 화면 공유 앱에서 다른 키를 누른 채 하는 `drag`, 수정 키를 쓰는 키 입력, 사용자가 수정 키를 누르고 있거나 Caps Lock이 켜져 있을 때의 키 입력
- `menu`를 지정하지 않은 오른쪽 클릭·Ctrl 클릭과 팝업 버튼 클릭, 팝업을 열 수 있는 키를 누르고 있는 `key`, 오른쪽 단추 `drag`. 열린 메뉴가 사용자의 키보드 입력을 가로챌 수 있기 때문입니다.
- 슬라이더, 스크롤 막대, 분할선, 스테퍼, 값 표시기가 아닌 곳에서 시작하는 `drag`와 `holdMs`. 네이티브 텍스트 필드에서 시작하는 `drag`는 글자 선택으로 처리합니다.
- Chromium·Electron 앱의 `move`, `holdMs`, 이모지를 포함한 `type`과, 슬라이더나 스크롤 막대가 아닌 곳에서 시작하는 `drag`. WebKit 웹 영역의 `move`도 거절합니다. 한글은 `type`으로 입력할 수 있고, 이모지는 `insertText`나 점유로 입력합니다.

화면 공유와 iPhone 미러링에는 현재 키보드 배열로 입력할 수 있는 글자만 보냅니다. 비밀번호 필드에 포커스가 있으면 `secure_field`, 보안 입력이 켜져 있으면 `secure_input`으로 거절하는 것은 점유와 같습니다.

**background 입력(Linux)**

X11과 Wayland에서 입력을 같은 뜻의 접근성(AT-SPI) 동작으로 바꿔 보냅니다. 앞에 있는 창, 키보드 포커스, 포인터를 바꾸지 않습니다. 다음 입력을 처리합니다.

- 단추, 체크박스, 라디오 단추, 토글, 링크를 왼쪽 단추로 한 번 누르는 `click`
- 편집 필드에 넣는 `type`(줄바꿈과 탭 같은 제어 문자 제외)과 편집 키 `backspace`, `forwarddelete`. 한 줄 필드에서는 `home`, `end`, `ctrl+a`도 됩니다.
- 메뉴 항목에 연결된 단축키(GTK 3 앱 제외)
- GTK 스크롤 영역에서 가로와 세로 중 한 방향으로만 하는 `scroll`

Wayland에서는 그 밖의 입력을 안전하게 전달할 방법이 없으므로 아무것도 보내지 않고 `background_unavailable`로 거절합니다. `move`와 `drag`, 오른쪽 클릭, 수정 키·`holdMs`·`keys`·여러 번 클릭, 접근성 요소가 없는 창이 여기에 해당합니다. GNOME처럼 창의 위치를 알 수 없는 컴포지터에서는 `click`과 `scroll`도 거절합니다.

X11에서는 접근성 동작으로 바꿀 수 없는 입력을 별도의 가상 포인터와 키보드(XInput2 마스터 장치)로 대상 창에 보냅니다. 사용자의 포인터와 키보드 포커스는 그대로이며, 직접 그린 화면도 누를 수 있습니다. 보낼 수 있는 입력은 앱의 툴킷에 따라 다릅니다.

| 툴킷 | 접근성 동작 외에 보내는 입력 |
| --- | --- |
| GTK 3, GTK 4 | 클릭(1~3번, 모든 단추, 수정 키, `holdMs`), `move`, `drag`, `scroll`, `key`(`holdMs`와 `keys` 포함), 한글을 포함한 `type` |
| Electron | 수정 키 없는 왼쪽 클릭 한 번, 왼쪽 단추 `drag`, 세로 `scroll`, 수정 키 없이 입력하는 ASCII 글자와 키 |
| Chromium | 수정 키 없이 입력하는 ASCII 글자와 키 |
| Qt, Tk, xterm, 툴킷을 확인하지 못한 앱 | 없음 |

- 창 관리자는 Openbox에서 확인했습니다. KWin의 X11 세션과 확인하지 않은 창 관리자에서는 접근성 동작만 됩니다.
- 다른 앱이 앞에 있을 때만 보냅니다. 입력할 자리를 다른 창이 덮고 있거나 입력을 받을 창을 확인할 수 없어도 거절합니다.
- 별도 장치로 보내는 키와 글자는 대상 창에서 지금 포커스가 있는 곳으로 갑니다. `target`으로 요소를 지정한 `key`와 `type`은 접근성 동작으로만 처리하므로, 직접 그린 화면에는 먼저 `click`으로 포커스를 준 뒤 `target` 없이 보냅니다.
- 창에 비밀번호 필드가 있는데 포커스가 일반 요소에 있는지 확인할 수 없거나, 창의 접근성 정보를 읽을 수 없으면 키와 글자를 보내지 않습니다.
- 입력을 보낸 뒤 앞에 있는 창이나 포커스가 바뀌면 멈추고 원래대로 되돌린 뒤 `input_failed`로 실패합니다. 일부가 전달되었을 수 있으므로 같은 입력을 다시 보내기 전에 결과를 확인합니다.
- 성공은 입력을 보냈다는 뜻입니다. 다른 프로그램이 X 서버의 입력을 가로채고 있으면 앱이 받지 못했을 수 있으므로 `expect`나 스크린샷으로 확인합니다.
- 가상 장치는 처음 쓸 때 만들고, X 서버가 끝날 때까지 남겨 두고 다시 씁니다.

`menu`를 지정한 클릭, 메뉴나 팝업을 여는 것으로 확인된 컨트롤, 비밀번호 필드, Esc, F10, `meta` 조합, `alt+tab`과 `alt`+기능 키, 최소화한 창은 X11과 Wayland 모두에서 거절합니다. `background_unavailable` 오류는 `takeover: true`를 쓰거나 `desktop_open`의 `private: true`로 앱을 열라고 안내합니다.

**점유의 시작과 종료**

- 점유는 run에서 점유가 필요한 첫 단계에서 시작하고, run 하나에 한 번만 시작합니다. 시작할 때 모든 화면 위쪽에 배너를 띄우고, 앞에 있던 앱과 포인터 위치를 기록하고, 대상 앱을 앞으로 가져옵니다. 대상 창은 키를 받고 첫 클릭에 반응하는 창(키 창)이 되어야 합니다. 기본으로는 사용자의 입력이 멈추기를 기다리지 않고 바로 시작합니다.
- `waitForIdleMs`를 주면 사용자의 입력이 그 시간 동안 없었는지 확인한 뒤 시작합니다. 기다리는 동안에는 입력 잠금을 놓아 다른 서버가 쓸 수 있게 하고, 끝나면 잠금을 다시 얻고 대상 창을 다시 확인합니다. `idleTimeoutMs` 안에 조건이 맞지 않으면 `user_active`로 실패합니다. macOS와 X11은 눌린 키와 단추가 없는지도 확인합니다. Wayland는 컴포지터의 `ext_idle_notifier_v1`로 확인하며, 눌린 키와 단추는 확인하지 못했다고 `warnings`에 적습니다. 점유하지 않는 단계는 기다리지 않습니다.
- run이 끝나거나 실패하거나 중단되면 배너를 닫고, 앞에 있던 앱과 포인터 위치를 되돌립니다. 입력 잠금은 이 복원이 끝난 뒤에 풉니다. 사용자가 그 사이에 스스로 앱을 바꾸었거나 포인터를 움직였으면 그것은 되돌리지 않습니다. `activate` 단계를 실행한 run은 대상 창을 앞에 둡니다. Umbriel과 sway에서는 커서 캡처 프로토콜로 포인터의 위치를 읽어 되돌리며, 위치를 읽지 못하면 되돌리지 않습니다. 되돌리지 못한 것은 결과의 `warnings`에 적습니다. GNOME에서는 포인터와 앞에 있던 창을 되돌리지 못합니다.
- 점유를 시작하지 못하면(배너를 띄울 수 없음, 앱을 앞으로 가져올 수 없음, 대상 창이 키 창이 되지 않음, 보안 입력이 켜져 있음) 입력을 보내지 않고 그 단계가 실패합니다. 같은 run의 뒤쪽 점유 단계는 다시 시도하지 않고 같은 사유로 바로 실패합니다.

**배너**

문구는 「a11y-autopilot이 마우스와 키보드를 사용 중입니다 · Esc 두 번으로 중단」입니다. Wayland에서는 Esc 두 번으로 멈출 수 없습니다. 사용자의 키 입력을 감지할 수 있으면 「a11y-autopilot이 마우스와 키보드를 사용 중입니다. 자동 입력 사이에 키를 누르면 중단됩니다.」를, 감지할 수 없으면 「a11y-autopilot이 마우스와 키보드를 사용 중입니다」만 보여 줍니다. 모든 화면의 위쪽에 가로로 한 줄씩 띄우며 클릭은 배너를 통과하고 키보드 포커스를 가져가지 않습니다. 배너는 서버가 같은 바이너리의 `banner` 하위 명령으로 띄우는 자식 프로세스입니다. 점유가 끝나면 배너를 숨기고, 다음 점유에 다시 쓰려고 자식을 5분 동안 남겨 둡니다. 자식은 서버가 열어 둔 stdin이 끝나면 곧바로 종료하므로 서버가 죽어도 배너가 남지 않습니다. 자식이 5초 안에 `ready`를 출력하지 못하면 죽이고 점유를 시작하지 않으며, 점유 도중 배너가 사라지면 그 뒤로는 아무 입력도 보내지 않습니다.

- macOS: 활성화되지 않는 accessory 앱의 NSPanel입니다. 모든 Space와 전체 화면 위에 있고, 메뉴 막대와 노치 아래에 놓입니다.
- Linux X11과 Wayland: X11은 화면(RandR 모니터)마다 override-redirect 창을, Wayland는 화면마다 layer-shell overlay를 띄우고 입력 영역을 비워 클릭이 통과하게 합니다. 글자는 시스템 글꼴에서 한글이 있는 것을 찾아(fontconfig, 없으면 글꼴 디렉터리) 직접 그립니다. 그런 글꼴이 없으면 영문 문구를, 글꼴이 하나도 없으면 글자 없이 띠만 보입니다. X11 창 이름은 `a11y-autopilot takeover banner`입니다.
- GNOME: layer-shell이 없어 배너를 띄우지 못합니다. GNOME 포털의 화면 공유 표시가 켜져 있는 것을 확인했을 때만 그 표시를 배너 대신 쓰고, `warnings`에 적습니다.

**중단**

점유 중에도 다른 단계와 같은 수단으로 멈춥니다. 클라이언트의 취소는 모든 환경에서 쓸 수 있고, Esc 두 번(`user_abort`)은 macOS와 Linux X11에서 쓸 수 있습니다. 사용자의 키 입력·클릭(`user_intervened`)은 macOS와 X11에서, 그리고 아래 조건이 맞는 Wayland에서 감지합니다. 서버가 보내는 합성 이벤트는 이 감지에 걸리지 않습니다. macOS는 보내는 모든 이벤트의 소스 사용자 데이터에 표식을 넣고, 입력 감시 탭이 표식이 있는 이벤트(그리고 이 프로세스가 보낸 이벤트)를 세지 않습니다. 합성 `key escape`를 두 번 보내도 run이 멈추지 않는 것을 실제 검증으로 확인했습니다. X11은 XInput2로 입력을 감시하고 서버가 직접 보낸 이벤트를 골라 뺍니다. `type`은 16글자마다 중단 여부를 확인하므로 긴 글자도 중간에 멈춥니다.

Wayland에서는 점유 중에, 서버가 입력을 보내지 않는 사이에 들어온 사용자의 입력만 감지합니다. 포인터를 움직인 것은 위치로 알아내고, 키 입력과 제자리 클릭은 컴포지터의 `ext_idle_notifier_v1` 프로토콜로 알아냅니다. RemoteDesktop 포털로 입력하는 KWin과 GNOME에서는 libei 1.6과 포털 버전 2 이상도 있어야 합니다. GNOME에서는 포인터의 위치를 읽을 수 없습니다. 감지하면 `user_intervened`로 멈추고, 입력을 보내기 직전의 검사에서 발견하면 `focus_lost`로 실패합니다. fcitx5 같은 입력기는 받은 키를 늦게 다시 보내므로, 입력기가 켜져 있으면 키를 보낸 뒤 최대 150 ms 동안은 키 입력과 제자리 클릭을 감지하지 않습니다. 긴 `type`에서는 이 구간이 대부분을 차지합니다. fcitx5를 켠 Umbriel에서 1,000자를 입력하는 도중 임의의 순간에 키나 제자리 클릭을 한 번 넣은 시험 12회에서는 한 번도 감지하지 못했습니다. 입력기가 없는 Umbriel과 KWin에서는 24회 모두 감지했습니다. 입력기를 켠 채로 `type`을 멈추려면 포인터를 움직이세요. 이 동안에도 포인터의 움직임은 감지합니다. 다시 보낸 키가 원래 창으로 가지 않도록, 점유를 끝내거나 다른 창으로 바꾸기 전에도 이 시간이 지나기를 기다립니다. 다른 창이 앞으로 나온 경우에도 `focus_lost`입니다. 감지를 쓸 수 있는지는 `desktop_info`의 `capabilities.userInputWatch`에 나옵니다.

**입력을 보내기 전에 하는 검사**

입력 하나하나가 다음을 먼저 확인하고, 하나라도 맞지 않으면 아무것도 보내지 않고 실패합니다.

| 실패 사유 | 조건 |
| --- | --- |
| `banner_failed` | 배너를 띄우지 못했거나 점유 도중 배너가 사라졌습니다. |
| `activation_failed` | 대상 앱(창)을 앞으로 가져오지 못했거나 대상 창이 키 창이 되지 않았습니다. 키 창이 아니면 첫 클릭은 창을 활성화하는 데만 쓰이고 키는 다른 창으로 가므로 아무것도 보내지 않습니다. |
| `secure_input` | macOS 보안 입력(Secure Event Input)이 켜져 있습니다. 누군가 비밀번호를 입력 중이거나 앱의 Secure Keyboard Entry가 켜진 상태입니다. 이 동안에는 사용자의 Esc 두 번을 볼 수 없으므로 클릭도 보내지 않습니다. Wayland에서는 창의 요소가 너무 많아 비밀번호 필드에 포커스가 있는지 확인하지 못한 경우이며, 키보드 입력만 거절합니다. |
| `focus_lost` | 대상 앱 말고 다른 앱(창)이 맨 앞이거나, KWin, Umbriel, sway에서 포인터가 서버가 옮긴 자리를 벗어났습니다. sway에서 패널 같은 레이어 표면이 키보드 포커스를 가진 경우와, `waitForIdleMs`를 기다리는 동안 포커스가 바뀐 경우도 해당합니다. 키와 클릭이 엉뚱한 곳으로 가지 않게 합니다. |
| `secure_field` | 키보드 포커스가 비밀번호 필드에 있습니다(`key`, `type`). 비밀번호 필드를 클릭하는 것은 막지 않지만, 그 뒤의 `key`·`type`은 이 사유로 거절합니다(macOS는 포커스가 가는 순간 보안 입력이 켜지므로 `secure_input`일 수 있습니다). 앞 단계가 포커스를 옮겼을 수 있는데 지금 포커스가 일반 요소인지 확인하지 못한 경우에도 이 사유로 거절합니다. |
| `obstructed` | 입력할 자리에 비밀번호 관리자나 시스템 보안 창이 있습니다. 화면이 잠겼거나 Noctalia의 polkit 인증 패널이 열렸을 때도 해당합니다. Noctalia가 응답하지 않으면 Umbriel에서는 일반 앱이 입력을 받는다고 확인할 수 있을 때만 입력을 보냅니다. 그 밖의 Wayland 컴포지터에서는 패널을 구분할 수 없어 입력을 거절합니다. |
| `occluded` | 클릭, 이동, 스크롤, 드래그를 시작할 자리를 다른 창이 덮고 있거나, 대상 창이 그 자리에 없습니다. 투명하거나 클릭을 통과시키는 창은 덮은 것으로 보지 않습니다. Umbriel과 sway는 창이 겹친 순서를 알려 주지 않으므로 대상 창이 위에 있는지 확인할 수 없는 경우도 해당합니다. |
| `offscreen` | 대상 요소에 화면 위의 영역이 없거나(숨김, 크기 0), 입력할 지점이 어느 화면에도 없습니다. Linux의 점유 `click`에서는 화면에 보이는 요소 안에서 누를 수 있는 지점을 찾지 못한 경우도 해당합니다. |
| `input_failed` | 플랫폼 호출이 실패했거나 그 환경에서 입력할 수 없는 글자입니다. 입력이 일부 전달된 뒤 끊긴 경우도 이 사유이므로, 다시 실행하기 전에 창의 상태를 확인합니다. |

대상 앱이 금지 앱이면 점유 단계가 있는 계획도 `forbidden_app`으로 거절합니다.

컴포지터가 알려 주지 않는 것은 확인할 수 없습니다. sway에서 레이어 표면이 포인터 자리를 덮고 있는지, GNOME에서 포인터 아래에 어떤 창과 필드가 있는지는 확인하지 못하며 `warnings`에 적습니다. GNOME에서는 AT-SPI로 활성 창을 찾아 금지 앱이면 포인터 입력도 거절합니다. 활성 창을 하나로 찾지 못하면 포인터는 보내고 경고를 적지만, 키와 글자는 보내지 않습니다.

**클릭 위치**

`target`을 준 `click`은 macOS에서 대상 요소의 프레임 가운데를 화면 좌표(포인트, 왼쪽 위가 원점)로 누릅니다. Linux의 점유는 가운데부터 요소 안의 아홉 지점을 차례로 확인해 그 요소가 받는 지점을 누르고, 요소가 화면 밖에 있으면 먼저 스크롤해 보이게 합니다. 스크롤한 뒤에도 누를 지점을 찾지 못하면 클릭하지 않고 `backend_error`로 실패합니다. 점유를 시작해 앱을 앞으로 가져온 뒤에 프레임을 읽습니다. 점유한 클릭은 화면 좌표로 가므로 클릭 직전에 그 자리에 다른 창이 있는지 확인합니다. 다른 앱의 창이 덮고 있으면 창이 앞으로 나올 때까지 잠깐 기다리고(macOS는 최대 0.5초), 그래도 덮고 있으면 클릭하지 않고 `occluded`로 실패합니다. 금지 앱이면 어느 환경에서도 보내지 않습니다.

**키 조합**

`key`의 값은 수정 키와 키 하나를 `+`로 이은 글자입니다. 대소문자를 구분하지 않습니다.

- 수정 키: `cmd`(`command`, `super`, `meta`, `win`), `ctrl`(`control`), `alt`(`opt`, `option`), `shift`. 마지막 요소가 누를 키입니다.
- 키: `return`(`enter`), `escape`(`esc`), `tab`, `space`, `backspace`, `forwarddelete`(`del`), `left`·`right`·`up`·`down`, `home`, `end`, `pageup`, `pagedown`, `f1`~`f20`, 글자 `a`~`z`, 숫자 `0`~`9`, 구두점 `` ` - = [ ] \ ; ' , . / ``(이름으로는 `minus`, `equal`, `comma`, `period`, `slash`, `backslash`, `semicolon`, `quote`, `grave`, `leftbracket`, `rightbracket`).
- `delete`는 뜻이 갈려서 받지 않습니다. 뒤로 지우는 키는 `backspace`, 앞으로 지우는 키는 `forwarddelete`입니다. `+` 키 자신은 `shift+equal`로 씁니다. 글자는 `type`으로 입력합니다.
- macOS는 키를 물리 키(ANSI 배열의 가상 키 코드)로 보냅니다. 수정 키는 키 이벤트의 플래그로 실어 보냅니다. Linux X11은 현재 키보드 배열에서 그 글자의 키 코드를 찾아 수정 키를 실제로 누릅니다.

**글자 입력**

macOS는 글자마다 유니코드 문자열을 실은 키 이벤트를 보내므로(`CGEventKeyboardSetUnicodeString`) 배열과 상관없이 한글도 들어갑니다. 입력 소스가 한글 같은 IME이면 IME가 끼어들 수 있으므로, 점유 전에 영문 입력 소스로 둡니다. Linux X11은 배열에 있는 글자는 그 키로, 없는 글자는 쓰지 않는 키 코드를 잠깐 빌려(키보드 매핑을 바꿨다가 되돌림, xdotool과 같은 방식) 입력합니다. Umbriel에서도 한글과 이모지를 입력할 수 있으며, fcitx5가 한글 모드여도 모드를 바꾸지 않고 ASCII 문자를 그대로 입력합니다. `\n`은 Return 키, `\t`는 Tab 키로 보냅니다.

fcitx5가 켜진 Umbriel에서 긴 글자는 접근성으로 편집할 수 있으면 `insertText`로, 그렇지 않으면 점유한 `paste`로 넣으세요. 격리한 Umbriel 1.1.0에서 fcitx5 5.1.25를 한글 모드로 두고 GTK 3 입력란에 ASCII와 한글 1,000자를 각각 5회씩 넣었습니다. `insertText`의 중앙값은 각각 5.1 ms와 4.0 ms, `paste`는 204.1 ms와 203.1 ms였습니다. 모든 입력이 원문과 일치했고, 붙여넣기는 10회 모두 클립보드의 글자와 HTML을 복원했습니다.

앱이 첫 글자를 처리하면서 새 비밀번호 필드를 만들고 즉시 포커스를 주면, `type`이 중단되기 전에 fcitx5가 이미 받은 키 하나가 그 필드에 들어갈 수 있습니다.

sway에서도 가상 키보드로 한글을 입력할 수 있습니다. GNOME은 글자 장치를 제공하지 않으므로, 현재 키보드 배열로 모두 입력할 수 있는 글자만 받습니다. 한글처럼 입력할 수 없는 글자가 하나라도 있으면 아무것도 입력하지 않고 `input_failed`로 거절합니다.

KDE Wayland에서는 KWin의 입력 인터페이스(EIS)가 제공하는 글자 장치로 한글과 이모지까지 보냅니다. libei 1.6이 필요합니다. KWin이나 libei가 글자 장치를 제공하지 않으면 ASCII 글자도 보내지 않고 `input_failed`로 거절합니다. XWayland 창에는 KWin이 직접 띄운 rootless XWayland임을 확인했을 때만 XTEST로 입력하고, 확인하지 못했거나 XWayland가 XTEST를 포털로 넘기도록 실행되었으면 `input_failed`로 거절합니다. 거절되면 `insertText`나 `setValue`를 쓰고, 접근성 요소가 없는 앱이면 `desktop_clipboard`로 글자를 쓴 뒤 `ctrl+v`(터미널은 `ctrl+shift+v`)로 붙여 넣습니다.

### `desktop_gesture {action, window | app, gesture?, steps?, screenshot?, idleMs?, showCursor?}`

키와 단추를 누른 상태를 여러 호출에 걸쳐 유지합니다. 끄는 도중의 화면을 보고 다음에 어디로 옮길지 정할 때 씁니다. 동작을 미리 정할 수 있으면 `desktop_run`의 `gesture` 단계로 한 번에 실행합니다.

1. `start`로 시작합니다. `window`나 `app`으로 창을 정하고, `steps`와 `screenshot: true` 중 하나 이상을 줍니다. 결과의 `gesture`가 이후 호출에 쓸 id입니다.
2. `advance`에 그 id와 `steps`나 `screenshot: true`를 주어 이어 갑니다. 필요한 만큼 되풀이합니다.
3. `finish`로 끝냅니다. 누르고 있던 키와 단추를 떼고, 앞에 있던 앱과 포인터를 되돌립니다.

```json
{"action": "start", "window": "w1", "steps": [{"op": "down", "at": {"x": 200, "y": 180, "frame": "f3"}}, {"op": "move", "dx": 60, "dy": 0, "durationMs": 200}], "screenshot": true}
```

```json
{"action": "advance", "gesture": "g1", "steps": [{"op": "move", "at": {"x": 420, "y": 260}, "durationMs": 200}, {"op": "up"}]}
```

```json
{"action": "finish", "gesture": "g1"}
```

결과는 `{"gesture": "g1", "active": true}`이고, 찍은 이미지가 있으면 `screenshots`와 이미지가 함께 나옵니다. `steps`의 형식과 쓸 수 있는 환경은 `desktop_run`의 `gesture` 단계와 같습니다. 배너를 띄우고 실제 입력을 보내는 점유이므로 위 「합성 입력」의 검사도 똑같이 적용됩니다. `takeover`는 생략해도 되며 `false`는 받지 않습니다.

- 마지막 호출이 끝난 뒤 `idleMs`(기본값 10000, 60000까지)가 지나거나, 시작한 뒤 120초가 지나면 스스로 끝납니다. 사용자의 입력, 창의 이동·크기 변경·닫힘, 포커스 이동으로도 끝납니다.
- 끝난 id를 쓰면 `gesture_ended`이며 `reason`(`idle_timeout`, `duration_elapsed`, `user_intervened`, `focus_lost` 등)에 이유가 있습니다. 모르는 id는 `unknown_gesture`입니다. 키나 단추를 떼거나 되돌리는 데 문제가 있었으면 `warnings`에 적습니다.
- 유지하는 동안 입력을 보내는 다른 호출은 `gesture_active`로 거절합니다. 접근성 조회와 스크린샷은 계속 쓸 수 있습니다.
- 유지하는 동안 입력 잠금을 쥐고 있으므로 다른 서버의 입력은 `input_busy`가 됩니다. 작업이 끝나면 바로 `finish`를 부릅니다.

### `desktop_control {action, reason?, durationMs?}`

입력 잠금과 배너를 여러 호출에 걸쳐 유지합니다. 점유하는 `desktop_run`을 이어서 여러 번 부를 때, 그 사이에 다른 서버가 끼어들거나 배너가 깜박이지 않게 합니다. 한 번의 호출로 끝나는 작업에는 필요하지 않습니다.

- `{"action": "acquire", "reason": "양식 입력", "durationMs": 120000}`으로 시작합니다. `durationMs`의 기본값은 60000이고 600000까지 쓸 수 있습니다. 결과는 `{"active": true, "reason", "remainingMs"}`입니다.
- 같은 연결에서 부르는 `desktop_run`과 `desktop_gesture`가 이 잠금과 배너를 그대로 씁니다. 배너만 유지할 뿐 입력을 대신 허용하지는 않으므로 단계마다 `takeover: true`는 그대로 필요합니다.
- `{"action": "state"}`는 남은 시간과 이유를, 제어 중이 아니면 `{"active": false}`를 돌려줍니다. `{"action": "release"}`로 끝냅니다. 시간이 다 되거나 연결이 끝나도 풀립니다.
- macOS와 X11에서는 사용자가 Esc를 두 번 누르면 끝납니다. Wayland에서는 사용자의 입력을 감지할 수 있을 때만 시작할 수 있고, 사용자가 키보드나 포인터를 쓰면 바로 끝납니다. 배너를 띄울 수 없는 GNOME에서는 쓸 수 없습니다.
- 이미 제어 중이면 `control_active`, 제스처를 유지하는 중이면 `gesture_active`, 다른 서버가 잠금을 쥐고 있으면 `input_busy`입니다.

### `desktop_screenshot {window | app | display, region?, maxWidth?, maxHeight?, saveTo?, image?}`

창이나 화면의 PNG 이미지를 돌려줍니다. 이미지와 함께 `at` 좌표에 쓸 frame 줄이 나옵니다.

```
frame f3 · 1280x800 px · window w1 "제목"
```

| 인자 | 설명 |
| --- | --- |
| `display` | 화면 전체를 찍습니다. `desktop_info`가 돌려준 화면 id, `active`, `all` 중 하나입니다. `all`은 화면마다 찍어 실제 배치대로 한 장에 합치며, 화면이 없는 빈 곳은 투명합니다. 화면마다 배율이 달라도 이 이미지의 좌표를 `desktop_run {"display": "all"}`의 `at`에 그대로 쓸 수 있습니다. |
| `region` | `{"x", "y", "width", "height", "frame"?}`입니다. 앞서 받은 이미지의 픽셀 좌표로 영역을 정하면 그 부분만 새로 찍습니다. 작은 글자를 크게 볼 때 씁니다. 이 이미지에도 frame id가 있지만 `frame`을 생략했을 때 쓰는 기본 frame은 바뀌지 않습니다. 다른 화면을 찍은 frame을 쓰면 `wrong_display`입니다. |
| `maxWidth`, `maxHeight` | 이미지의 최대 크기입니다. 더 크면 비율을 유지하며 줄입니다. 기본값은 1280과 896이고, 3840과 2400까지 쓸 수 있습니다. |
| `saveTo` | 이미지를 저장할 새 `.png` 파일의 절대 경로입니다. 이미 있는 파일이나 심볼릭 링크이면 `file_exists`, 쓰지 못하면 `output_error`입니다. |
| `image` | `false`이면 이미지를 돌려주지 않습니다. 파일로만 저장하거나, 좌표의 기준이 될 frame만 새로 만들 때 씁니다. 기본값은 `true`입니다. |

`saveTo`나 `image: false`를 주면 결과에 `{"frame", "width", "height", "target", "note", "path"}` 객체가 함께 나옵니다. `path`는 저장한 파일의 경로이고 저장하지 않았으면 `null`입니다. `note`는 안내문이며 없으면 `null`입니다.

- macOS는 창이 뒤에 있어도 그 창만(붙은 시트 포함) 찍습니다. `region`을 주었거나 창이 최대 크기보다 작으면 화면의 실제 해상도로, 그 밖에는 1배율(포인트당 픽셀 1개)로 찍습니다. 최소화한 창은 찍지 못합니다. 숨겼거나 다른 Space에 있는 창은 마지막으로 보인 모습을 돌려주고 안내문을 붙입니다.
- Linux X11은 포털을 거치지 않고 X 서버에서 직접 읽습니다. 다른 창에 가려진 창도 찍습니다. Composite 확장을 쓸 수 없으면 화면에서 잘라 내며, 이때 다른 창이 그 자리를 덮고 있으면 이미지 대신 오류를 돌려줍니다. 화면에 보이지 않는 창은 찍지 못합니다.
- KDE Wayland는 KWin의 화면 캡처 기능으로 그 창만 찍습니다. `a11y-autopilot install`이 만드는 데스크톱 항목이 필요합니다. 실패하면 스크린샷 포털로 데스크톱 전체를 찍어 대상 자리를 잘라 내며, 이때는 위에 겹친 창도 보입니다. 화면마다 배율이 다르면 이 이미지는 `at`에 쓸 수 없습니다.
- Umbriel은 컴포지터의 캡처 프로토콜로 그 창만 찍습니다. `install`은 필요하지 않습니다. 창의 그림자 때문에 이미지 크기가 창과 맞지 않으면 그 이미지는 `at`에 쓸 수 없습니다.
- 그 밖의 Wayland 컴포지터에서 화면(`display`)은 `ext-image-copy-capture`, `wlr-screencopy`, ScreenCast 포털 순서로 쓸 수 있는 것으로 찍으며, 이미지를 좌표로 쓸 수 있습니다. 포털로 찍으려면 `gst-launch-1.0`과 GStreamer의 PipeWire·PNG 플러그인이 필요합니다. GNOME이 이 경우입니다.
- sway의 창 이미지는 화면 이미지에서 창 자리를 잘라 낸 것이므로 위에 겹친 창도 보입니다. 창이 화면 하나 안에 완전히 들어 있지 않으면 오류를 돌려줍니다. GNOME에서 창을 찍으면 스크린샷 포털의 전체 화면 이미지를 돌려주며, 이 이미지는 `at`과 `region`에 쓸 수 없습니다.
- 스크린샷 포털이 거절하면 이유를 담은 오류를 돌려주고, 15초 안에 응답하지 않으면 요청을 취소하고 오류를 돌려줍니다. 응답하지 않는 포털에서는 요청 취소를 기다리는 시간까지 합쳐 약 17초가 걸립니다. 확인 창이 원인일 수 있는 상태(앱 ID가 등록되지 않았거나 저장된 권한이 없는 상태)이면 그 오류에 `install`을 안내하는 문장이 붙습니다.

### `desktop_record {kind, window | app | display, count?, fps?, durationMs?, maxWidth?, maxHeight?, saveTo?}`

창이나 화면을 일정한 간격으로 찍거나(`kind: "frames"`), 시스템이 재생하는 소리를 녹음합니다(`kind: "audio"`). 애니메이션이나 전환처럼 한 장으로 확인할 수 없는 변화를 볼 때 씁니다.

| 인자 | `frames` | `audio` |
| --- | --- | --- |
| `window`, `app`, `display` | 정확히 하나를 지정합니다. | 쓸 수 없습니다. |
| `count` | 찍을 프레임 수이며 1~120입니다. 반드시 지정합니다. | 쓸 수 없습니다. |
| `fps` | 초당 프레임 수이며 1~15입니다. 기본값은 5입니다. | 쓸 수 없습니다. |
| `durationMs` | 찍는 시간의 한도이며 120000까지입니다. `count`를 채우지 않아도 이 시간에 끝납니다. | 녹음할 시간이며 300000까지입니다. 반드시 지정합니다. |
| `maxWidth`, `maxHeight` | 프레임의 최대 크기이며 범위와 기본값은 `desktop_screenshot`과 같습니다. | 쓸 수 없습니다. |
| `saveTo` | 프레임마다 PNG 파일(`frame-001.png` 등)을 저장할 폴더의 절대 경로입니다. 없으면 만듭니다. | 새로 만들 `.wav` 파일의 절대 경로입니다. 반드시 지정합니다. |

- `frames`의 결과는 프레임마다 `frame`(`at`에 쓸 id), `number`, `timestampMs`, `elapsedMs`, `changed`(앞 프레임과 달라졌는지), `width`, `height`, `coordinates`(좌표로 쓸 수 있는지)를 담습니다. `saveTo`가 없으면 달라진 프레임만 모은 이미지 한 장을 함께 돌려주고, 그 안의 위치를 `sheet`에 적습니다. `saveTo`가 있으면 이미지 대신 파일 경로를 `path`에 적습니다. 녹화가 끝나면 마지막 프레임이 그 대상의 기본 frame이 됩니다. macOS, X11, KWin, Umbriel에서 쓸 수 있습니다.
- `audio`는 시스템 재생음만 48 kHz 스테레오 16비트로 저장하고 마이크는 열지 않습니다. 결과는 `path`, `durationMs`, `bytes`, `peak`, `sampleRate`, `channels`입니다. 서버를 띄우는 환경에 `A11Y_AUTOPILOT_ALLOW_AUDIO=1`이 있어야 합니다(아래 「필요한 권한」). 취소하면 파일을 남기지 않습니다.
- 이미 있는 파일은 덮어쓰지 않고 `file_exists`로, 파일을 쓰지 못하면 `output_error`로 실패합니다.

### `desktop_annotate {window | app | display, op?, marks?, ids?, at?, dx?, dy?, frame?, durationMs?, animate?, render?, clear?}`

창이나 화면 위에 상자, 화살표, 글자 같은 표시를 겹쳐 보여 줍니다. 클릭은 표시를 통과하고, 표시는 포커스를 가져가지 않으며 서버가 찍는 이미지에도 나오지 않습니다. 다른 캡처 프로그램에는 보일 수 있습니다.

`op` 없이 `marks`를 주면 그 대상의 표시를 모두 새 표시로 바꿉니다. 표시마다 id가 붙으므로 일부만 고칠 수도 있습니다.

```json
{"window": "w1", "marks": [
  {"kind": "rect", "target": "e18", "label": "여기를 누르세요"},
  {"kind": "arrow", "points": [[120, 300], [260, 220]], "color": [255, 80, 0, 255]}
], "frame": "f3", "animate": true}
```

```json
{"window": "w1", "op": "move", "ids": [2], "dx": 40, "dy": 0}
```

| 호출 | 필드 | 동작 |
| --- | --- | --- |
| `op` 없음 | `marks`, `frame?`, `durationMs?`, `animate?` | 표시를 새로 그립니다. |
| `"op": "add"` | 위와 같음 | 기존 표시 위에 더 그립니다. |
| `"op": "remove"` | `ids`, `animate?` | 표시를 지웁니다. |
| `"op": "move"`, `"op": "duplicate"` | `ids`, `dx`, `dy`, `frame?`, `animate?` | 표시를 옮기거나, 옮긴 자리에 복사본을 만듭니다. 복사본에는 새 id가 붙습니다. |
| `"op": "pick"`, `"op": "erase"` | `at`, `frame?` (`erase`는 `animate?`도) | 그 점에 그려진 가장 위쪽 표시의 id를 돌려주거나, 그 표시를 지웁니다. |
| `"op": "list"` | 없음 | 아래에서 위 순서로 표시의 id와 종류를 돌려줍니다. |
| `"clear": true` | `animate?` | 그 대상의 표시를 모두 지웁니다. |
| `"render": true` | `marks`, `frame?` | 화면에 표시하지 않고 표시만 그린 투명 PNG를 돌려줍니다. |

- 창을 대상으로 하면 `marks`의 좌표는 `frame`의 픽셀입니다. `frame`을 생략하면 그 창의 마지막 전체 스크린샷을 씁니다. 위치 대신 `target`에 요소의 ref를 줄 수도 있습니다.
- `display`에는 `desktop_info`의 화면 id만 쓸 수 있습니다. 좌표는 그 화면의 왼쪽 위에서 잰 논리 좌표이며, `frame`과 `target`은 쓸 수 없습니다.
- `at`(`[x, y]`)과 `dx`, `dy`는 `frame`을 주면 그 스크린샷의 픽셀, 생략하면 대상의 왼쪽 위에서 잰 논리 좌표입니다.
- `durationMs`는 표시를 보여 줄 시간입니다. 새로 그릴 때의 기본값은 60000이고 600000까지 쓸 수 있습니다.
- `animate: true`이면 획이 그려지고 글자가 나타나고 표시가 옮겨지는 과정이 보입니다. 시스템의 동작 줄이기가 켜져 있으면 바로 적용합니다.

표시의 종류(`kind`)와 위치는 다음과 같습니다.

| `kind` | 위치 |
| --- | --- |
| `box`(외곽선), `fill`(채움), `rect`(옅은 채움과 외곽선) | `x`, `y`, `width`, `height` |
| `line`, `polyline`, `freehand`, `arrow`, `marker`(반투명한 굵은 선) | `points`(`[x, y]` 2~2048개) |
| `angle`(각도와 도수) | `points` 3개. 꼭짓점이 두 번째입니다. |
| `circle` | `center`, `radius` |
| `arc` | `center`, `radius`, `start`, `sweep`. 오른쪽에서 시계 방향으로 잰 각도이며, `sweep`은 0이 아닌 -360~360입니다. |
| `text`, `label`, `platter`(글자 뒤에 판을 그림) | `at`, `text` |

`label`, `color`(`[R, G, B, A]`, 0~255), `strokeWidth`(0~128), `size`(글자 크기, 4~256)는 생략할 수 있습니다. `angle`과 `arc`에는 `target`을 쓸 수 없습니다.

결과는 대상(`window` 또는 `display`)과 `ids`를 담으며, `list`는 `marks`, `pick`은 `id`(없으면 `null`)를 돌려줍니다. 모르는 id가 하나라도 있으면 `unknown_mark`이고 아무것도 바꾸지 않습니다.

대상 하나에 표시 16,384개, 점 262,144개까지 그릴 수 있고 요청 하나는 8 MiB까지입니다. 표시가 차지하는 면적을 겹친 것까지 모두 더해 33,554,432픽셀을 넘거나, 그리는 데 2초가 넘게 걸리면 적용하지 않습니다.

창이 움직이거나, 크기가 바뀌거나, 닫히거나, 최소화되면 표시도 사라집니다. 다른 창이 대상 창을 덮어도 표시는 그 위에 보입니다. 비밀번호 필드는 `secure_field`로 거절합니다. 창의 위치를 알 수 없거나 layer-shell이 없는 Wayland 컴포지터(GNOME 등)에서는 `overlay_unavailable`로 실패합니다. sway에서는 주석을 확인하지 않았습니다. 합성기가 없는 X11에서는 반투명한 색이 불투명하게 보일 수 있습니다.

**커서 표시**

`desktop_run`과 `desktop_gesture`의 `showCursor`는 서버가 조작하는 위치를 별도의 커서로 보여 줍니다. 클릭할 때마다 물결이 퍼지고, 끌 때는 꼬리가 따라가며, 단추를 누르고 있는 동안 눌린 상태로 보입니다. 마지막 입력에서 약 1.5초가 지나면 사라집니다. 환경 변수 `A11Y_AUTOPILOT_CURSOR_STYLE=umbra`(또는 `dark`)로 어두운 모양을 고릅니다.

### 비공개 데스크톱(Linux)

`desktop_open`에 `private: true`를 주면 사용자의 화면에 보이지 않는 1920×1200 가상 데스크톱에서 앱을 엽니다. 사용자가 컴퓨터를 쓰는 동안 `background`로 되지 않는 드래그나 단축키가 필요할 때, 접근성 요소가 없는 앱을 좌표로 조작할 때 씁니다.

- 서버마다 하나이며, 이후의 `private: true` 호출은 같은 데스크톱에 앱을 엽니다. 이 데스크톱의 창, 요소, frame의 id에는 `p1w2`, `p1e3`, `p1f4`처럼 앞에 번호가 붙고, `desktop_windows`의 행에는 `private: true`가 붙습니다. 창을 `app` 이름으로 고르면 사용자의 창이 우선이므로 창 id를 씁니다.
- 창을 다루는 다른 도구에도 이 id를 그대로 씁니다. 한 호출에 두 데스크톱의 id를 섞으면 `invalid_arguments`입니다. `desktop_run`의 `background`와 `takeover`는 모두 가상 데스크톱 안의 실제 입력으로 보내므로 사용자의 포인터, 키보드, 클립보드를 건드리지 않습니다. `display`는 사용자의 화면만 가리키며, 오디오는 녹음할 수 없습니다.
- `desktop_gesture`와 `desktop_control`은 사용자의 데스크톱에서만 됩니다. 비공개 데스크톱에서 누른 채 동작하려면 `desktop_run`의 `gesture` 단계를 씁니다.
- KWin, Umbriel, Xvfb 순서로 쓸 수 있는 것을 찾아 띄웁니다. 공통으로 `dbus-daemon`이 필요하고, KWin에는 `pipewire`가, Xvfb에는 `openbox`와 `xauth`가 더 필요합니다. 어느 것도 띄우지 못하면 `private_session_unavailable`이며 메시지에 이유를 적습니다.
- 앱은 사용자의 홈 폴더와 설정을 그대로 씁니다. 화면과 입력만 분리하므로 앱이 저장하거나 지우는 파일은 사용자의 파일입니다.
- 창이 60초 동안 하나도 없거나 서버가 끝나면 데스크톱과 그 안의 앱을 종료합니다. 그 뒤에 이전 id를 쓰면 `private_session_gone`입니다.
- 창을 하나의 프로세스로만 여는 앱이 이미 사용자의 데스크톱에서 실행 중이면, 새 창이 그쪽에 열리거나 나타나지 않을 수 있습니다. 이때는 `private_window_missing`입니다. 그 앱을 먼저 종료하고 다시 엽니다.

### 접근성이 없는 앱

Alacritty, Blender, mpv처럼 화면을 직접 그리는 앱과 접근성 연결이 없는 Java Swing 앱은 접근성 요소를 내놓지 않습니다. 이런 앱은 스크린샷과 좌표로 조작합니다. GNOME에서는 창 대신 `display`를 대상으로 같은 순서를 따릅니다.

1. `desktop_windows`로 창 id를 얻습니다. Linux에서도 이런 앱의 창이 목록에 나옵니다.
2. `desktop_screenshot`으로 창 이미지를 받습니다. 작은 부분은 `region`으로 다시 찍습니다.
3. `desktop_run`에서 `at`으로 클릭하고, `target` 없이 `type`과 `key`를 보냅니다.
4. 결과는 스크린샷을 다시 찍어 확인합니다. 읽을 값이 없으므로 `expect`에는 창 조건(`exists`, `gone`)만 쓸 수 있습니다.

```json
{
  "window": "w4",
  "items": [
    {"id": "run-command", "steps": [
      {"op": "click", "at": {"x": 640, "y": 400, "frame": "f3"}, "takeover": true},
      {"op": "type", "text": "ls -la\n", "takeover": true}
    ]}
  ]
}
```

GTK 앱에서 창의 접근성 트리는 읽히는데 일부 화면만 직접 그려져 있으면, X11에서는 `background: true`로도 그 화면을 좌표로 누를 수 있습니다(위 「background 입력(Linux)」). 창 전체에 접근성 정보가 없는 앱은 툴킷을 확인할 수 없으므로 점유하거나 비공개 데스크톱에서 엽니다.

접근성이 없는 앱에서는 비밀번호 필드를 구별할 수 없으므로 비밀번호를 입력하는 화면에 글자를 보내지 않도록 주의합니다. Java Swing 앱은 Linux에서 `a11y-autopilot install --java`를 실행하면 접근성 트리를 내놓습니다(아래 「필요한 권한」).

### Chromium·Electron 앱의 접근성

Chromium과 Electron 앱은 보조 기술이 요청하기 전까지 웹 내용의 접근성 트리를 만들지 않습니다. 서버가 자동으로 켜므로 보통은 따로 할 일이 없습니다.

- macOS는 도구 호출에서 그 앱을 지정하면 실행 중인 앱의 접근성을 켭니다. Chrome, Edge, Brave, Vivaldi 같은 Chromium 계열과 Electron, Flutter, Firefox가 대상입니다. 앱마다 처음 한 번은 내용이 나올 때까지 최대 2.5초를 기다립니다. `app` 없이 창 전체를 나열할 때는 켜지 않습니다.
- Linux는 서버가 접근성 버스에 처음 연결할 때 세션의 접근성(`org.a11y.Status`의 `IsEnabled`)을 켭니다. 실행 중인 Qt와 Firefox는 이 변경에 반응하지만, 이미 실행 중인 Chromium과 Electron 앱은 반응하지 않을 수 있습니다. `desktop_open`으로 새로 여는 Chromium·Electron 앱에는 `--force-renderer-accessibility`를 자동으로 붙입니다. 이미 실행 중인 앱이면 결과의 `note`가 그 옵션으로 다시 열라고 안내합니다.

사용자의 Chrome 탭을 조작할 때는 아래 「브라우저 릴레이」를 쓸 수 있습니다.

## 안전 장치

- **ref 신원 확인**: 동작 직전에 요소의 역할과 이름을 다시 읽어서 ref를 읽었을 때와 비교합니다. 다르면 그 항목을 `stale_ref`로 실패 처리하고 동작을 보내지 않습니다. 비활성 요소는 누르지 않습니다. `{role, name}` 대상은 이름으로 찾는 것이므로, 이름이 바뀌었을 때 창을 다시 훑어서 새 이름의 요소를 찾습니다.
- **금지 앱**: 비밀번호 관리자와 시스템 보안 프로세스(Passwords, 1Password, Bitwarden, KeePassXC, Keychain Access, SecurityAgent, polkit·kwallet·pinentry 대화창 등)는 관찰과 조작을 모두 거절합니다. 창 목록에서 빼고, 이름으로 직접 지정하면 `forbidden_app` 오류를 돌려줍니다. 앱은 번들 ID, 프로세스 이름, 표시 이름으로 판정합니다.
- **다른 앱의 요소가 섞인 창(macOS)**: 메뉴 막대 창(`MenuBarAgent`)에는 실행 중인 모든 앱의 메뉴와 상태 항목이 들어 있습니다. 이런 창에서도 금지 앱의 요소는 트리와 검색 결과에서 빼고, 그 위치나 포커스로 찾으면 거절합니다.
- **비밀번호 필드**: 필드의 역할이 `securetextfield`이면 값을 읽지 않습니다. macOS는 subrole을 확인하고, Linux는 AT-SPI 비밀번호 역할을 확인합니다. 백엔드가 값을 돌려주더라도 엔진이 버립니다. 이런 필드에는 `setValue`와 `insertText`도 보내지 않고, `read`로도 읽지 않습니다. 서버를 띄우는 사람이 `A11Y_AUTOPILOT_ALLOW_SECURE_INPUT=1`을 주면 쓰기만 허용됩니다(위 「서버의 입력 정책」). GTK4 앱이 `Gtk.Entry`의 글자만 가리고 입력 목적을 비밀번호나 PIN으로 지정하지 않으면, AT-SPI에 일반 필드와 구분할 정보가 없어 보호할 수 없습니다.
- **사용자 개입 감지**: macOS와 Linux X11에서는 `desktop_run`이 도는 동안에만 키 입력과 클릭을 셉니다. macOS는 listen-only CGEventTap을, X11은 XInput2를 씁니다. 이벤트를 막거나 바꾸지 않습니다. 대상 앱이 맨 앞에 있는 상태에서 입력이 들어오면 남은 단계를 멈추고 `user_intervened`를 돌려줍니다. Esc를 1초 안에 두 번 누르면 어느 앱에서든 `user_abort`로 멈춥니다. 감시는 실행이 시작될 때 만들고 끝날 때 없앱니다. 서버가 보낸 입력은 가려내어 세지 않습니다. Wayland는 전역 키 감시를 허용하지 않으므로 점유 중이거나 `desktop_gesture`, `desktop_control`로 입력을 쥐고 있을 때만 감지하고(위 「중단」), 그 밖의 실행은 MCP 취소로 멈춥니다.
- **합성 입력 안전 장치**: 합성 입력은 `background: true`나 `takeover: true`가 있는 단계, 또는 서버의 입력 정책이 방식을 정한 단계에서만 보냅니다. `A11Y_AUTOPILOT_TAKEOVER=refuse`로 점유를 모두 막을 수 있습니다. 점유는 화면 위쪽 배너가 떠 있는 동안에만 보내고, 입력마다 배너, 보안 입력(macOS), 맨 앞 앱, 비밀번호 필드를 확인합니다(위 「합성 입력」). 비밀번호 관리자와 시스템 보안 창은 합성 입력에서도 거절합니다. 비밀번호 필드에는 위 설정으로 허용하지 않는 한 글자를 입력하지 않습니다. 접근성 요소가 없는 앱에서는 비밀번호 필드를 찾을 수 없으므로 이 확인을 하지 못합니다.
- **입력이 눌린 채 남지 않게 하기**: 서버가 강제로 종료되어도 도우미 프로세스가 서버가 누르고 있던 키와 단추를 뗍니다. macOS의 합성 입력, X11의 점유와 `background` 입력, KWin과 Umbriel의 제스처에 적용됩니다. 뗄 때까지 입력 잠금을 쥐고 있으므로 다른 서버가 그 사이에 입력을 시작하지 못합니다.
- **프로세스 간 입력 잠금**: `desktop_run`과 `desktop_gesture`, `desktop_control`, `desktop_open`, `desktop_clipboard`의 쓰기, macOS의 `desktop_menu`는 `~/.cache/a11y-autopilot/input.lock`에 `flock`을 걸고 실행합니다. 최대 5초 기다려도 잠그지 못하면 `input_busy`로 끝납니다. 읽고 기다리기만 하는 계획은 잠그지 않습니다. omp와 pi가 각자 띄운 서버가 같은 화면에서 동시에 조작하지 못하게 하는 장치입니다. `A11Y_AUTOPILOT_LOCK_FILE`로 경로를 바꿀 수 있습니다.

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

omp 19.8.14는 도구 정의를 저장해 두고 30일 동안 씁니다. 그래서 바이너리를 새로 설치해도 다음 세션의 첫 턴에는 옛 정의가 보입니다. 저장한 정의는 `env`가 바뀌면 다시 읽으므로, 다음처럼 바이너리의 체크섬을 넣어 두면 새로 설치한 뒤 첫 세션부터 새 정의를 씁니다. 서버는 이 변수를 읽지 않습니다.

```json
"env": {"A11Y_AUTOPILOT_BUILD": "!cksum < /절대/경로/a11y-autopilot"}
```

pi는 MCP 클라이언트를 내장하지 않으므로 MCP 어댑터 확장이 필요합니다. 어댑터가 읽는 설정 파일의 위치와 키 이름은 어댑터마다 다를 수 있어서 이 저장소에서는 확인하지 않았습니다. 일반적인 `mcpServers` 형식은 위 예시와 같습니다.

KDE Wayland에서 `desktop_screenshot`을 쓰려면 등록한 바이너리로 `a11y-autopilot install`을 한 번 실행합니다. 점유를 처음 쓸 때 데스크톱이 묻는 창까지 없애려면 `--allow-input`을 붙입니다(아래 「필요한 권한」).

서버의 동작을 바꾸는 환경 변수는 이 설정에서 줍니다. 예를 들어 점유를 금지하려면 다음과 같이 적습니다.

```json
{
  "mcpServers": {
    "a11y-autopilot": {
      "type": "stdio",
      "command": "/절대/경로/a11y-autopilot",
      "args": [],
      "env": {"A11Y_AUTOPILOT_TAKEOVER": "refuse"}
    }
  }
}
```

| 환경 변수 | 용도 |
| --- | --- |
| `A11Y_AUTOPILOT_TAKEOVER`, `A11Y_AUTOPILOT_ALLOW_SECURE_INPUT` | 입력 정책과 비밀번호 필드 입력(위 「서버의 입력 정책」) |
| `A11Y_AUTOPILOT_CURSOR`, `A11Y_AUTOPILOT_CURSOR_STYLE` | 커서 표시와 그 모양(위 `desktop_annotate`) |
| `A11Y_AUTOPILOT_ALLOW_AUDIO` | 시스템 오디오 녹음 허용(아래 「필요한 권한」) |
| `A11Y_AUTOPILOT_LOCK_FILE` | 입력 잠금 파일의 경로(위 「안전 장치」) |

## 필요한 권한

권한은 서버를 띄운 앱(터미널이나 omp를 실행한 앱)에 부여합니다.

| 플랫폼 | 권한 | 용도 |
| --- | --- | --- |
| macOS | 손쉬운 사용(Accessibility) | 필수입니다. 없으면 모든 호출이 `permission_denied`입니다. 합성 입력(`background`, `takeover`)을 보내는 데도 같은 권한을 씁니다. |
| macOS | 화면 및 시스템 오디오 녹화 | `desktop_screenshot`, `desktop_record`, `desktop_observe`의 `screenshot`에 필요합니다. |
| macOS | 입력 모니터링 | 사용자 개입 감지에 필요합니다. 없으면 감지 없이 실행하고 결과에 경고를 넣습니다. |
| Linux | 세션 D-Bus와 AT-SPI 버스 접근 | 데스크톱 세션 안에서 실행해야 합니다. `DBUS_SESSION_BUS_ADDRESS`와 `XDG_RUNTIME_DIR`가 필요합니다. |
| KDE Wayland | 스크린샷 허용 | `desktop_screenshot`에 필요합니다. `a11y-autopilot install`로 한 번 등록합니다(아래). |
| KDE Wayland | 원격 제어(키보드·포인터) 허용 | 점유에 필요합니다. 처음 쓸 때 데스크톱이 묻는 창에서 허용하거나, `a11y-autopilot install --allow-input`으로 미리 허용합니다. |
| GNOME(Wayland) | 키보드·포인터 제어와 화면 공유 허용 | 점유와 화면(`display`) 캡처에 필요합니다. 처음 쓸 때 데스크톱이 묻는 창에서 키보드, 포인터, 조작할 모니터를 허용합니다. 화면 캡처에는 `gst-launch-1.0`, GStreamer의 PipeWire·PNG 플러그인, PipeWire 세션 관리자도 필요합니다. |

Linux X11은 X 서버를 직접 쓰고 Umbriel과 sway는 컴포지터의 프로토콜을 직접 쓰므로, 스크린샷과 점유에 포털도 `install`도 필요하지 않습니다. Chrome 확장이나 Java 접근성을 쓸 때만 `install`을 실행합니다.

### 시스템 오디오 녹음을 허용합니다

`desktop_record`의 `audio`는 기본으로 꺼져 있습니다. MCP 클라이언트 설정에서 서버의 환경 변수로 `A11Y_AUTOPILOT_ALLOW_AUDIO=1`을 주고 서버를 다시 시작하면 쓸 수 있습니다. 사용자가 듣는 소리가 모두 파일에 남으므로 필요한 장비에서만 켭니다. macOS는 13 이상이어야 하고, Linux는 PipeWire와 WirePlumber의 `pw-record`와 `wpctl`이 필요합니다.

### KDE Wayland: `install`로 스크린샷 권한을 등록합니다

서버를 MCP 클라이언트에 등록한 뒤 KDE Wayland에서는 한 번 `install`을 실행합니다. 포털로 스크린샷을 찍는 그 밖의 Wayland 데스크톱에서도 같습니다. 데스크톱 세션 안에서(`DBUS_SESSION_BUS_ADDRESS`가 있는 셸에서) 실행해야 합니다. 이전 버전으로 `install`한 적이 있어도 다시 실행합니다. KWin이 창 캡처를 허용하는 데 필요한 줄이 데스크톱 항목에 추가되었기 때문입니다.

```sh
a11y-autopilot install     # 등록합니다. 다시 실행해도 결과가 같습니다.
a11y-autopilot install --allow-input   # 스크린샷과 함께 키보드·포인터 제어도 미리 허용합니다(KDE).
a11y-autopilot status      # 등록 상태, 저장된 권한, 접근성 버스에 연결할 수 있는지 확인합니다.
a11y-autopilot uninstall   # install이 만든 것을 모두 지웁니다. 이미 없어도 오류가 아닙니다.
a11y-autopilot install --java   # Java Swing·AWT 앱의 접근성만 설치합니다(아래). status와 uninstall에도 붙일 수 있습니다.
```

Linux에서 `status`는 `accessibility bus` 줄에 연결할 수 있는지 표시합니다. 접근성 버스에 연결할 수 없거나 필요한 데스크톱 설정이 빠져 있으면 종료 코드가 1입니다.

`install`은 두 가지를 만듭니다.

- 데스크톱 항목 `~/.local/share/applications/io.github.zerodice0.A11yAutopilot.desktop`입니다. `$XDG_DATA_HOME`이 있으면 그 아래 `applications`에 만듭니다. 사용자에게 보이지 않는 항목(`NoDisplay=true`)이며, `Exec`는 `install`을 실행한 파일의 절대 경로입니다. KWin은 이 항목의 `X-KDE-DBUS-Restricted-Interfaces`를 보고 창 캡처를 허용합니다.
- 포털 권한 저장소(`org.freedesktop.impl.portal.PermissionStore`)의 `screenshot` 표 안 `screenshot` 항목에, 앱 ID `io.github.zerodice0.A11yAutopilot`의 값 `yes`입니다.

이 두 가지는 스크린샷 권한을 위한 것입니다. 같은 명령이 Chrome 확장용 호스트 매니페스트도 다루며, 그 부분은 두 플랫폼에서 같습니다(아래 「브라우저 릴레이」).

서버는 포털에 스크린샷을 요청하기 전에 같은 D-Bus 연결에서 `org.freedesktop.host.portal.Registry.Register`로 이 앱 ID를 포털에 밝힙니다. 포털은 앱 ID와 같은 이름의 데스크톱 항목을 찾고, 그 항목의 `Exec` 프로그램이 있어야 등록을 받아 줍니다. 등록된 앱 ID의 권한은 권한 저장소에서 찾습니다. `install`이 끝나면 포털에 직접 등록해 보고 결과를 보여 줍니다.

**왜 필요한가**: 앱 ID를 밝히지 않은 프로세스는 포털에게 신원 불명의 프로그램입니다. 이런 프로그램이 비대화형으로 스크린샷을 요청하면 최신 xdg-desktop-portal은 사용자에게 접근 확인 창을 띄우도록 데스크톱 백엔드에 요청합니다. MCP 클라이언트가 서버를 부릴 때는 그 창에 답하는 사람이 없어서 15초 시간 제한에 걸립니다. 확인 창이 열려 있는 동안에는 포털이 다른 호출에도 답하지 않으므로, 한 번의 시도가 포털을 멈추게 만들기도 합니다. 그렇다고 빈 앱 ID(앱 ID를 밝히지 않은 요청)에 권한을 줄 수는 없습니다. 그 권한은 앱 ID를 밝히지 않는 모든 프로그램에 열리기 때문입니다. 그래서 서버에 고정 앱 ID를 주고, 그 ID에만 권한을 기록합니다.

- 서버 파일을 옮기거나 지웠다면 새 위치에서 `install`을 다시 실행합니다. 데스크톱 항목의 `Exec` 프로그램이 없으면 포털이 등록을 거절하고, 그러면 확인 창이 다시 뜹니다. `status`는 포털이 거절한 이유를 그대로 보여 줍니다.
- 포털에 `Registry` 인터페이스가 없는 오래된 xdg-desktop-portal에서는 서버가 등록을 건너뛰고 예전처럼 요청합니다. 이때 `install`은 아무 효과가 없으며, `status`는 그 사실을 알려 줍니다.
- 확인 창이 열려 있는 동안 포털이 멈춰 있으면 `install`의 포털 확인도 5초 뒤에 답을 얻지 못하고 종료 코드 1로 끝납니다. 창에 답하거나 `systemctl --user restart xdg-desktop-portal`로 포털을 다시 시작한 뒤 `status`로 확인합니다.

### KDE Wayland: 키보드·포인터 제어를 허용합니다

점유는 xdg-desktop-portal의 RemoteDesktop 인터페이스로 입력을 보냅니다. 기본 `install`은 이 권한을 주지 않으므로, 처음 점유할 때 데스크톱이 허용할지 묻는 창을 띄웁니다. 서버는 최대 30초를 기다립니다. 허용하면 포털이 준 토큰을 `${XDG_STATE_HOME:-~/.local/state}/a11y-autopilot/remote-desktop-token`(권한 0600)에 저장해 다음 점유 때 다시 씁니다.

`a11y-autopilot install --allow-input`은 권한 저장소의 `kde-authorized` 표 안 `remote-desktop` 항목에 이 앱 ID의 값 `yes`를 기록해서 창 없이 점유하게 합니다. 이 서버를 실행하는 MCP 클라이언트가 묻지 않고 키보드와 포인터를 쓸 수 있게 되므로, 그래도 되는 장비에서만 실행합니다. `status`의 `input` 줄이 허용 여부를 보여 주며, 이 값은 종료 코드에 반영하지 않습니다. `uninstall`은 이 권한과 저장한 토큰도 지웁니다. `--allow-input`은 Linux에서만 받습니다.

GNOME도 같은 포털을 쓰므로 허용한 뒤의 토큰을 같은 파일에 저장해 다시 씁니다. `--allow-input`이 기록하는 권한은 KDE 전용이라 GNOME의 확인 창에는 효과가 없습니다.

### Linux: `install --java`로 Java 앱의 접근성을 켭니다

Java의 Swing과 AWT 앱은 AT-SPI 연결이 따로 있어야 접근성 트리를 내놓습니다. `a11y-autopilot install --java`는 루트 권한 없이 이 연결만 `${XDG_DATA_HOME:-~/.local/share}/a11y-autopilot/java`에 설치하고, 스크린샷 권한과 Chrome 매니페스트는 건드리지 않습니다. 시스템에 `java-atk-wrapper`가 있으면 그것을 쓰고, 없으면 pacman이나 APT의 패키지를 내려받아 필요한 파일만 풉니다. pacman 계열에서는 `curl`과 `bsdtar`가 필요합니다.

- 기본으로는 `desktop_open`으로 여는 Java 앱에만 적용합니다. 이미 실행 중인 앱에는 적용되지 않으므로 종료한 뒤 `desktop_open`으로 다시 엽니다.
- `--all-apps`를 붙이면 `~/.config/environment.d/80-a11y-autopilot-java.conf`를 만들어, 다음 로그인부터 사용자가 실행하는 모든 JVM에 적용합니다. 이때 `java`를 실행할 때마다 JVM이 `Picked up JAVA_TOOL_OPTIONS`를 출력하므로, 출력을 해석하는 도구가 있으면 쓰지 않습니다.
- `status --java`는 설치 상태를 보여 주고 `uninstall --java`는 Java 연결만 지웁니다. `--all-apps`로 설치했으면 다시 로그인한 뒤 `uninstall --java`를 한 번 더 실행해야 모두 지워집니다.

### macOS: `status`로 물려받은 권한을 확인합니다

macOS의 권한은 서버를 띄운 앱(터미널 등)에 속하고, 사용자가 시스템 설정에서만 줄 수 있습니다. 그래서 권한에 관해서는 `install`과 `status`가 같은 일을 합니다. 이 프로세스가 물려받은 권한(손쉬운 사용, 화면 및 시스템 오디오 녹화, 입력 모니터링)을 확인해서 보여 주고, 없는 권한은 시스템 설정에서 어느 앱에 줘야 하는지 안내합니다. 권한을 요청하는 창은 띄우지 않으며, 하나라도 없으면 종료 코드가 1입니다. `uninstall`은 권한에 관해 지울 것이 없습니다. Chrome 확장용 호스트 매니페스트는 별도로 다룹니다(아래 「브라우저 릴레이」).

## 브라우저 릴레이 (Chrome 확장)

사용자가 로그인해 둔 실제 Chrome의 탭을 읽고 조작하는 도구(`browser_tabs`, `browser_observe`, `browser_run`, `browser_screenshot`)입니다. Chrome 136부터 기본 프로필에서는 `--remote-debugging-port`가 무시되므로 CDP 포트로 접속하는 방식은 쓸 수 없습니다. 그래서 이 저장소의 Chrome 확장(`extension/`)이 `chrome.debugger`로 탭에 붙고, Native Messaging으로 이 바이너리와 이어집니다. `desktop_*` 도구와 달리 접근성 API가 아니라 Chrome의 디버거 인터페이스로 페이지에 입력 이벤트를 보냅니다. 운영체제의 키보드·포인터 입력은 쓰지 않으며, 대상 탭이 뒤에 있어도 됩니다. 이 도구들에는 손쉬운 사용 같은 운영체제 권한이 필요하지 않습니다.

```
MCP 서버 ──Unix 소켓──▶ 네이티브 호스트 ──stdio 프레임──▶ Chrome 확장 ──chrome.debugger──▶ 탭
omp·pi가 실행            Chrome이 실행                      MV3 서비스 워커
(browser_* 도구)         (같은 바이너리)
```

- MCP 서버와 네이티브 호스트는 같은 바이너리입니다. 도구를 호출할 때마다 소켓(`~/.cache/a11y-autopilot/relay.sock`, `A11Y_AUTOPILOT_RELAY_SOCKET`으로 바꿉니다)에 연결하고, 호스트가 요청을 확장에 전달합니다. 소켓은 권한이 0600이며, 연결한 프로세스의 uid가 같은 사용자일 때만 받습니다. TCP나 WebSocket 포트는 열지 않습니다.
- 확장이 `connectNative`를 부르면 Chrome이 이 바이너리를 호스트로 실행합니다. 첫 인자의 확장 id가 고정 id와 다르면 아무것도 하지 않고 끝납니다.
- 소켓 연결 하나가 탭 하나의 사용권입니다. 같은 탭을 두 서버가 동시에 조작하지 못하며, 나중에 온 호출은 최대 10초 기다린 뒤 `tab_busy`를 돌려줍니다. 연결이 끊기면 사용권이 풀리고 디버거가 탭에서 떨어집니다.
- 소켓이 하나이므로 호스트도 하나만 서비스합니다. 먼저 뜬 호스트가 소켓을 쥐고, 나중에 뜬 호스트(다른 Chrome 프로필 등)는 기다리다가 먼저 뜬 호스트가 끝나면 이어받습니다.
- 계획의 의미(대상 해석, 신원 확인, 조건 대기, 실패 보고)는 이 바이너리가 처리합니다. 확장은 탭을 나열하고 도구가 연 탭을 관리하며, 디버거를 연결해 트리를 읽거나 화면을 찍고 요소에 동작을 보냅니다. 임의의 CDP 명령이나 스크립트는 받지 않습니다.

### 설치

1. `a11y-autopilot install`을 실행합니다. Chrome이 네이티브 호스트 매니페스트를 찾는 폴더에 `io.github.zerodice0.a11y_autopilot.json`을 씁니다. macOS는 `~/Library/Application Support/Google/Chrome/NativeMessagingHosts`, Linux는 `${XDG_CONFIG_HOME:-~/.config}/google-chrome/NativeMessagingHosts`입니다. Chromium이나 Edge처럼 다른 브라우저는 `A11Y_AUTOPILOT_NATIVE_HOSTS_DIR`로 그 브라우저의 폴더를 지정합니다. 매니페스트에는 이 바이너리의 절대 경로와, 고정 확장 id 하나만 허용하는 `allowed_origins`가 들어 있습니다. 바이너리를 옮겼다면 다시 실행합니다.
2. Chrome에서 `chrome://extensions`를 열고 개발자 모드를 켠 뒤 「압축해제된 확장 프로그램을 로드합니다」로 이 저장소의 `extension/` 폴더를 고릅니다. `install`이 끝에 그 폴더의 경로를 안내합니다.
3. `a11y-autopilot status`의 `relay` 줄이 `connected (extension …)`이면 연결된 것입니다.

바이너리를 새 버전으로 바꿨으면 `extension/` 폴더도 같은 버전으로 바꾸고 `chrome://extensions`에서 확장을 새로고침합니다. 확장과 호스트는 새로고침할 때까지 이전 버전으로 동작하며, 이전 버전에 없는 기능을 쓰면 `extension_outdated`가 나옵니다.

확장은 `tabs`로 탭을 나열하고, `debugger`로 페이지를 읽거나 조작합니다. `nativeMessaging`은 로컬 호스트에 연결하는 데, `alarms`는 끊긴 연결을 다시 시도하는 데 씁니다. `storage`는 도구가 연 탭의 ID를 `chrome.storage.session`에 기록하는 데만 씁니다. 서비스 워커가 다시 시작해도 기록은 남지만, 브라우저를 종료하거나 확장을 새로고침하면 지워집니다.

Chrome은 네이티브 메시징 연결이 열려 있는 동안 확장의 서비스 워커를 유지합니다. 호스트가 끊기면 확장이 1초부터 30초까지 간격을 늘려 가며 다시 연결하고, 서비스 워커가 멈춘 경우를 위해 30초마다 알람으로 깨어나 연결을 확인합니다. `uninstall`은 매니페스트만 지웁니다. 확장은 `chrome://extensions`에서 직접 제거합니다. `status`는 릴레이 상태를 보여 주지만 종료 코드에는 반영하지 않습니다. 종료 코드는 지금까지처럼 데스크톱 권한만 따릅니다.

확장 id는 `djdflgmklcdpbbdgelhnkmjdncnpkfcb`로 고정되어 있습니다. `extension/manifest.json`의 `key`(공개키)에서 Chrome이 계산하는 값이며, `src/browser/protocol.rs`의 `EXTENSION_ID`와 같아야 합니다. 둘이 같은지는 테스트가 확인합니다. 저장소에는 공개키만 두고 비밀키는 두지 않습니다. 키를 새로 만들면 확장 id가 바뀌므로 `key`와 `EXTENSION_ID`를 함께 고칩니다.

```sh
openssl genrsa 2048 | openssl pkcs8 -topk8 -nocrypt -out key.pem
openssl rsa -in key.pem -pubout -outform DER | base64 | tr -d '\n'                                                    # manifest.json의 "key"
openssl rsa -in key.pem -pubout -outform DER | openssl dgst -sha256 -binary | head -c 16 | xxd -p | tr '0-9a-f' 'a-p'    # 확장 id
```

### 도구 계약

`browser_tabs`를 뺀 도구는 모두 `tab`으로 탭을 고릅니다. `tab`은 `browser_tabs`가 돌려준 탭 id(정수)이거나 제목이나 URL에 포함된 글자입니다. 글자는 탭 하나에만 맞아야 하며, 둘 이상에 맞으면 `ambiguous_tab` 오류입니다.

#### `browser_tabs {query?}`

열려 있는 탭을 나열합니다. `query`는 제목이나 URL에 포함된 글자이며 대소문자를 구분하지 않습니다.

```json
{"tabs":[{"tab":1140900116,"title":"Media tester","url":"http://127.0.0.1:52309/browser_page.html","active":true,"window":1140899001}],"hiddenTabs":1}
```

비밀번호 관리자 웹앱의 탭은 목록에서 빼고 `hiddenTabs`에 개수만 적습니다.

도구가 연 탭에는 `openedBy`가 붙습니다. 이 서버에서 열었으면 `"this session"`, 다른 서버나 이전 세션에서 열었으면 `"another session"`입니다. 사용자가 연 탭에는 이 항목이 없습니다. `"another session"`으로 표시된 탭은 본인이 열었던 탭이 아니면 이동하거나 닫지 마세요.

`query`에 맞는 탭이 하나뿐이면 목록 JSON 뒤에 그 탭의 화면 트리도 별도의 글로 돌려줍니다. 형식은 `browser_observe`와 같고 ref를 바로 쓸 수 있으므로 다시 관찰할 필요가 없습니다. 크기는 16 KiB까지이며, 넘으면 긴 목록부터 줄이고 줄인 사실을 적습니다. 이때는 탭에 디버거가 잠깐 붙습니다. 다른 실행이 탭을 쓰고 있거나 화면을 읽을 수 없으면 기다리지 않고, 탭 목록과 함께 `page not read: …`로 이유를 알립니다.

#### `browser_observe {tab, query?, maxDepth?, diff?}`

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
- 노드는 800개까지 보여 줍니다. 더 큰 페이지에서는 긴 목록이 앞쪽 자식만 보여 주고 `- … +N more children not shown`으로 나머지 개수를 적어서 페이지의 어느 부분도 통째로 빠지지 않게 합니다. 이때 트리 끝에 안내 줄이 붙습니다. 보이지 않는 줄은 `query`로 찾습니다(아래). 확장이 읽는 노드는 10000개까지이고, 넘으면 페이지의 앞부분만 읽었다고 안내합니다.
- `diff: true`는 같은 탭을 마지막으로 읽었을 때와 비교해서 추가(`+`), 삭제(`-`), 변경(`~`)된 줄만 돌려줍니다. `browser_tabs`나 `browser_run`이 화면을 함께 돌려준 것도 읽은 것으로 봅니다. 이때 `maxDepth`는 쓰지 않습니다.
- 비밀번호 입력란은 역할이 `securetextfield`이고 값이 없습니다.
- `<iframe>` 안의 내용은 읽지 못합니다.

`query`를 주면 이름이나 값에 그 글자가 들어 있는 요소만 찾아서 보여 줍니다. 긴 표나 목록에서 한 줄을 찾을 때 씁니다. 대소문자와 띄어쓰기 개수는 구분하지 않습니다.

```
{"tab": "주문 관리", "query": "1137"}

tab 1140900117 "주문 관리" · url http://127.0.0.1:52309/orders.html · 11 nodes around 1 match for "1137"
- rootwebarea "주문 관리" [ref=b1] (focused)
  - table [ref=b3]
    - rowgroup [ref=b11]
      - row [ref=b513]
        - cell "1137" [ref=b514]
        - cell "김하늘" [ref=b515]
        - cell [ref=b516]
          - button "취소" [ref=b517]
```

- 찾은 요소가 표의 행, 목록 항목, 트리 항목, `article`, 대화상자 안에 있으면 그 전체를 보여 줍니다. 그래서 같은 행의 단추를 ref로 바로 누를 수 있습니다. 노드가 60개를 넘는 묶음은 전체를 보여 주지 않습니다.
- 그런 묶음 안에 있지 않으면 같은 부모 아래의 앞 2개와 뒤 5개 요소를 함께 보여 줍니다.
- 노드는 300개까지 보여 주고, 다 보여 주지 못하면 나머지 개수를 적습니다. 확장이 읽은 노드(10000개까지) 전체에서 찾습니다.
- 페이지 제목은 찾는 대상이 아닙니다. 여러 요소에 나뉘어 있는 글자는 한 번에 찾지 못하므로 일부만 넣습니다.
- `diff`와 함께 쓸 수 없고, `maxDepth`는 쓰지 않습니다. 찾은 뒤의 `diff`는 이때 읽은 화면 전체와 비교합니다.

#### `browser_run {tab?, url?, items, close?, vars?, saveAs?, settleMs?, stopOnMismatch?}` 또는 `browser_run {plan, vars?, settleMs?, stopOnMismatch?}`

새 계획을 실행하려면 `tab` 또는 `url` 중 하나 이상을 지정합니다.

계획 전체를 한 번에 실행하고 실패한 항목만 돌려받습니다. 항목, `expect`, `settleMs`, `stopOnMismatch`는 `desktop_run`과 같고, 단계의 `op`와 대상이 다릅니다. 사내 웹앱에서 파일을 열고, 미리보기 모드를 바꾸고, 재생 시각을 정하는 작업은 이렇게 한 번에 실행합니다.

```json
{
  "tab": "Media tester",
  "vars": {"seconds": 12},
  "saveAs": "제거 결과 미리보기",
  "items": [
    {
      "id": "제거 결과 미리보기",
      "steps": [
        {"op": "setFiles", "target": {"role": "button", "name": "이미지·영상 열기"}, "files": "~/Downloads/clip.mp4"},
        {"op": "click", "target": {"role": "button", "name": "제거 결과"}},
        {"op": "fill", "target": {"role": "spinbutton", "name": "재생 시각(초)"}, "value": "${seconds}"}
      ],
      "expect": {"target": {"role": "spinbutton", "name": "재생 시각(초)"}, "equals": "${seconds}"}
    }
  ]
}
```

`{"plan": "제거 결과 미리보기", "vars": {"seconds": 30}}`이나 `a11y-autopilot run "제거 결과 미리보기" seconds=30`으로 다시 실행합니다. `${name}`은 입력할 텍스트, 키, 파일 경로, 요소 이름이나 CSS 선택자, `expect`와 `until`의 비교값에 쓸 수 있습니다. 글자 그대로 `${name}`을 넣으려면 `$${name}`으로 씁니다.

저장할 때 HTTP(S) 탭의 주소에서 쿼리 문자열과 프래그먼트(`#` 뒤)를 제외하고 스킴, 호스트, 포트, 경로를 기록합니다. 주소에 사용자 이름이나 비밀번호가 포함되어 있으면 저장하지 않습니다. 재실행할 때는 같은 주소의 탭이 정확히 하나 열려 있어야 합니다. 제목으로는 찾지 않으며, 쿼리나 프래그먼트만 다른 탭도 같은 페이지로 봅니다. 탭을 찾지 못하거나 여러 개가 일치하면 후보를 알려 주고 아무것도 실행하지 않습니다. `ref`의 역할과 이름이 중복되어 `notSaved`가 나오면 해당 요소만 가리키는 CSS 선택자를 쓰면 됩니다.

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

`expect`는 `desktop_run`의 요소 조건(`equals`, `pattern`, `state`)에 `contains`(글자를 포함)를 더합니다. 비교하는 글자는 입력란이면 값이고, 그 밖의 요소이면 화면에 보이는 글자입니다. `state`에는 `desktop_run`의 상태에 더해 `pressed`, `unpressed`, `expanded`, `collapsed`, `mixed`도 쓸 수 있습니다. 창 조건(`window`)은 쓸 수 없습니다.

실행 전에 요소의 역할과 이름을 확장이 다시 읽어서 ref를 읽었을 때와 비교합니다. 다르면 `stale_ref`로 그 항목을 실패 처리하고 아무것도 보내지 않습니다.

결과는 `desktop_run`과 같은 형식이며 `window` 대신 `tab`이 들어 있습니다.

```json
{"tab": 1140900116, "done": 1, "total": 1, "ms": 68, "failures": []}
```

실행이 끝나면 결과 JSON 뒤에 화면에서 바뀐 줄을 별도의 글로 돌려줍니다. 다시 관찰하지 않고 여기 나온 ref로 다음 실행을 이어 갈 수 있습니다.

```
tab 1140900116 "Media tester" · diff against the previous observation (+0 -0 ~2, 34 nodes now)
~ button "원본" [ref=b7]
~ button "제거 결과" [ref=b8] (pressed)
```

- 그 탭을 마지막으로 읽었을 때와 비교합니다. 읽은 적이 없으면 실행을 시작할 때의 화면과 비교합니다. 실행 중에 다른 페이지로 이동했으면 비교하지 않고 새 화면의 트리를 16 KiB까지 돌려줍니다.
- 화면을 120 ms 간격으로 읽어 두 번 연속 같으면 돌려줍니다. 1초가 지나도 계속 바뀌면 그때의 화면과 함께 아직 바뀌는 중이라고 적습니다. 서버의 응답처럼 더 늦게 나타나는 결과는 계획 끝에 `wait`의 `until`이나 `expect`를 넣어 기다립니다.
- 새로 생긴 줄, 바뀐 줄, 전에 있다가 다시 나타난 줄, 사라진 줄 순서로 적습니다. 모두 합해 8 KiB를 넘으면 종류마다 앞뒤를 남기고 가운데를 줄인 뒤 줄인 개수를 적습니다. 다시 나타난 줄과 사라진 줄은 더 짧게 줄입니다.
- 화면이 붙는 응답에는 MCP의 `structuredContent`가 없습니다. 구조화된 결과만 보여 주는 클라이언트에서 화면이 빠지거나, 둘 다 보여 주는 클라이언트에서 두 번 나오지 않게 하려는 것입니다.
- 일부 항목이 실패해도 화면을 돌려줍니다. 화면을 읽지 못하면 실행 결과는 그대로 두고 `page not read after the run: …`으로 이유를 적습니다. `stopped`로 중단된 실행에는 화면이 붙지 않습니다.
- 비밀번호 입력란의 값은 여기에도 나오지 않습니다. 마지막 단계가 비밀번호 관리자 웹앱으로 이동시켰으면 화면을 보여 주지 않습니다.
- `a11y-autopilot run`으로 실행하면 화면을 읽지 않습니다.

##### 새 탭 열기, 재사용하기, 닫기

`url`만 주면 새 탭을 사용자가 보고 있는 탭 뒤에 열고, 페이지를 불러온 뒤 `items`를 실행합니다. 여러 페이지를 차례로 보려면 결과의 `tab`과 다음 `url`을 함께 보내 같은 탭을 재사용하세요. 마지막 요청에는 `close: true`를 지정하세요.

```json
{"url": "https://example.com/book", "stopOnMismatch": true, "items": [
  {"id": "1 fill", "steps": [
    {"op": "wait", "until": {"target": {"selector": "#name"}, "state": "exists"}, "timeoutMs": 10000},
    {"op": "fill", "target": {"selector": "#name"}, "value": "Ada"}]}
]}
```

```json
{"tab": 1140900130, "url": "https://example.com/book", "done": 1, "total": 1, "ms": 41, "failures": []}
```

- 새 탭을 열 때 이 서버가 연 다른 탭이 남아 있으면 `openTabs`에 그 탭의 ID가 나옵니다. 새로 열지 않고 그중 하나를 재사용할 수 있습니다.
- `url`로 페이지를 열면 바뀐 줄만 나열하지 않고 트리를 16 KiB까지 돌려줍니다. `items: []`를 주면 항목을 실행하지 않고 화면만 읽습니다.
- 결과의 `url`은 불러온 뒤의 주소입니다. 새 페이지가 열렸지만 15초 안에 다 불러오지 못하면 `"loading": true`를 붙이고 실행합니다. 기존 탭에서 15초가 지나도 새 페이지가 열리지 않았으면 `navigation_timeout`을 반환하며, 이전 페이지에서는 아무 항목도 실행하지 않습니다.
- `close: true`를 주면 모든 항목이 성공하고 실행이 중단되지 않았을 때만 화면을 읽은 뒤 탭을 닫습니다. 닫으면 `"closed": true`, 닫지 않으면 `"closed": false`가 나옵니다. 닫기를 시도했으나 실패한 경우에는 `notClosed`에 이유가 나옵니다. `tab`, `items: []`, `close: true`만 주면 화면을 읽지 않고 탭을 닫습니다. Chrome이 닫기 전에 변경 사항을 확인하도록 디버거는 잠깐 연결합니다.
- `http://`와 `https://` 주소만 받습니다. 사용자 이름이나 비밀번호가 든 주소, 비밀번호 관리자 웹앱, Chrome 웹 스토어는 이동하기 전에 거절합니다. 다르게 적은 주소(`https://vault%2Ebitwarden.com/` 등)도 Chrome이 해석한 주소로 확인합니다. 이동한 곳이 비밀번호 관리자 웹앱이거나 Chrome이 제한한 페이지면 읽거나 조작하지 않습니다.
- 주소는 글자 그대로 쓰며 `${name}`을 바꾸지 않습니다. `url`과 `close`는 `saveAs` 또는 `plan`과 함께 쓸 수 없습니다. 반복할 작업이면 탭을 열어 둔 뒤, 결과의 `tab`에서 `saveAs`로 한 번 더 실행해 저장합니다.

##### 실패와 중단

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
| `forbidden_tab` | 실행 중에 탭이 비밀번호 관리자 웹앱으로 이동했습니다. 남은 단계는 보내지 않습니다. |

계획을 시작하기 전에 실패하면 아무것도 실행하지 않고 도구 오류를 돌려줍니다.

| 오류 | 의미 |
| --- | --- |
| `browser_unavailable` | 확장이 연결되어 있지 않습니다. Chrome이 꺼져 있거나, 확장을 로드하지 않았거나, 호스트 매니페스트가 없습니다. 메시지에 설치 순서를 안내합니다. |
| `extension_disconnected`, `extension_not_ready`, `extension_outdated` | 호출 도중 연결이 끊겼거나, 확장이 아직 준비되지 않았거나, 확장이 이 서버보다 오래됐습니다(확장 폴더를 갱신하고 새로고침합니다). |
| `no_tab`, `ambiguous_tab` | `tab`에 맞는 탭이 없거나 둘 이상입니다. 후보를 메시지에 적습니다. |
| `forbidden_tab` | 비밀번호 관리자 웹앱의 탭입니다. |
| `restricted_tab` | `chrome://` 페이지, 다른 확장의 페이지, `view-source:`, Chrome 웹 스토어처럼 Chrome이 확장에 디버깅을 허용하지 않는 탭입니다. |
| `tab_busy` | 다른 실행이 그 탭을 10초 넘게 쓰고 있습니다. |
| `debugger_busy`, `attach_failed` | 그 탭에 이미 다른 디버거가 붙어 있거나, Chrome이 디버거 연결을 거절했습니다. 이유를 메시지에 적습니다. |
| `relay_timeout`, `relay_error` | 확장이 30초 안에 응답하지 않았거나, 응답을 해석하지 못했습니다. |
| `not_own_tab` | 도구가 열지 않은 탭입니다. 주소로 이동하거나 닫을 수 없습니다. |
| `unsaved_changes` | 페이지가 이동하거나 닫히기 전에 확인을 요청했습니다. 탭은 그대로 둡니다. 이동 시에는 오류로, 닫을 때에는 `notClosed`로 반환합니다. |
| `navigation_failed`, `navigation_timeout` | Chrome이 새 페이지를 열지 못했거나 15초 안에 새 페이지가 열렸음을 확인하지 못했습니다. |
| `unload_check_failed`, `close_timeout` | 페이지에 변경 사항이 있는지 확인하지 못했거나 Chrome이 탭을 닫았는지 확인하지 못했습니다. 닫을 때에는 `notClosed`로 반환합니다. |
| `invalid_arguments` | 인자가 올바르지 않습니다. 메시지에 잘못된 위치를 적습니다. |

#### `browser_screenshot {tab, target?, fullPage?, maxWidth?, maxHeight?, saveTo?, image?}`

탭의 PNG 이미지를 돌려줍니다. 차트, 이미지, 배치처럼 트리로 알 수 없는 것을 볼 때 씁니다. 다른 탭 뒤에 있는 탭도 찍으며, 탭을 앞으로 가져오거나 사용자의 포커스를 옮기지 않습니다.

```
tab 1140900116 · url http://127.0.0.1:52309/browser_page.html · 1280x720 px
```

| 인자 | 설명 |
| --- | --- |
| `target` | 요소 하나만 찍습니다. `browser_run`의 대상과 같습니다. 화면 밖에 있으면 스크롤해서 보이게 합니다. |
| `fullPage` | `true`이면 창에 보이는 부분이 아니라 페이지 전체를 찍습니다. `target`과 함께 쓸 수 없습니다. |
| `maxWidth`, `maxHeight` | 이미지의 최대 크기입니다. 더 크면 비율을 유지하며 줄입니다. 기본값은 1280과 896이고 `fullPage`이면 높이가 2000입니다. 3840과 16384까지 쓸 수 있습니다. |
| `saveTo`, `image` | `desktop_screenshot`과 같습니다. 다만 `image: false`는 `saveTo`와 함께 써야 합니다. |

- `saveTo`를 주면 `{"tab", "url", "width", "height", "shows", "path"}` 객체가 함께 나옵니다. `shows`는 이미지에 담긴 부분의 크기(CSS 픽셀)입니다.
- `fullPage`와 창보다 큰 `target`은 페이지를 잠시 그 크기로 배치해서 찍습니다. 이때 페이지에 `resize` 이벤트가 일어날 수 있습니다.
- 최소화된 창의 탭은 Chrome이 그리지 않아 찍을 수 없습니다. 창을 되돌리지 않고 `window_minimized`로 거절합니다. `browser_observe`와 `browser_run`은 그대로 쓸 수 있습니다.
- Chrome이 3초 안에 페이지를 그리지 못하면 `capture_failed`, 요소에 보이는 영역이 없으면 `not_visible`입니다. 다른 실행이 그 탭을 쓰고 있으면 끝나기를 10초까지 기다립니다.
- 비밀번호 관리자 웹앱의 탭은 `forbidden_tab`으로 거절합니다. 찍기 전과 후의 주소를 모두 확인하므로, 찍는 동안 그런 주소로 이동하면 이미지를 돌려주지도 저장하지도 않습니다.
- 이미지에는 페이지에 보이는 것이 그대로 담깁니다. 페이지가 비밀번호를 가리지 않고 보여 주고 있으면 이미지에도 보입니다.

### 안전 장치

- **고정된 확장 하나만 허용합니다.** 호스트 매니페스트의 `allowed_origins`에는 위의 확장 id 하나만 있고, 호스트도 실행 인자의 origin을 한 번 더 확인합니다.
- **같은 사용자의 프로세스만 연결합니다.** 소켓 파일은 0600이고 연결할 때 상대 프로세스의 uid를 확인합니다. 웹페이지가 닿을 수 있는 포트는 없습니다.
- **확장의 기능은 고정되어 있습니다.** 호출자가 보낸 스크립트나 CDP 명령은 실행하지 않습니다. 페이지에서 실행하는 함수는 확장에 들어 있으며, 호출자의 입력은 인자로만 넘깁니다.
- **도구가 연 탭만 주소로 이동하거나 닫을 수 있습니다.** 서버와 확장이 모두 확인합니다. 페이지가 저장하지 않은 변경 사항 때문에 확인을 요청하면, 변경 사항을 버리지 않고 이동이나 닫기를 취소합니다.
- **비밀번호 입력란은 읽지도 쓰지도 않습니다.** Chrome은 접근성 값을 점(•)으로 가려서 보내지만 그 점의 수로 길이가 드러납니다. 그래서 확장이 비밀번호 입력란을 찾아 값과 하위 노드를 없애고 역할을 `securetextfield`로 바꿔 보내며, 서버도 이런 노드의 값을 버립니다. `fill`, `type`, 글자 키는 대상이 비밀번호 입력란이면 거절합니다.
- **비밀번호 관리자 웹앱은 거절합니다.** Bitwarden, 1Password, LastPass, Dashlane, Keeper, NordPass, Enpass, RoboForm, Google 비밀번호 관리자, Proton Pass의 주소(하위 도메인 포함)를 가진 탭은 `browser_tabs`에서 빼고 관찰과 조작을 모두 거절합니다(`forbidden_tab`). 실행 중에 이동하는 경우도 막기 위해 페이지에 동작을 보내기 직전과 페이지에서 읽은 직후마다 탭의 주소를 확인하고, 해당하면 실행을 멈춥니다. 주소를 확인한 직후의 수 밀리초 사이에 이동이 끝나는 경우까지는 막지 못합니다. 목록은 `src/browser/policy.rs`에 있습니다.
- **Chrome의 알림이 남습니다.** 탭에 디버거가 붙어 있는 동안 Chrome이 「이 브라우저를 디버깅하고 있습니다」 막대를 보여 줍니다. 사용자가 막대에서 취소하면 실행이 멈춥니다. 디버거는 탭을 읽거나 실행한 직후에 떼어 내며, 호출이 끝나지 않고 연결이 끊겨도 호스트가 대신 뗍니다.
- **입력 잠금은 탭 단위입니다.** 같은 탭을 두 서버가 동시에 조작하지 못합니다(위 「구조」). 서로 다른 탭은 동시에 조작할 수 있습니다.

### 한계

- `<iframe>` 안의 내용은 트리에 들어가지 않고 조작할 수도 없습니다.
- 페이지가 링크나 스크립트로 연 탭은 도구가 직접 연 탭이 아닙니다. 예를 들어 `target="_blank"` 링크로 열린 탭은 주소로 이동하거나 닫을 수 없습니다.
- 다른 출처의 프레임이나 실제 이동에만 반응하는 페이지는 이동 전에 확인 요청을 감지하지 못할 수 있습니다. Chrome이 이때 확인창을 띄우면 취소하지만, 화면이 있는 Chrome에서는 대상 탭이 잠시 또는 계속 앞에 나올 수 있습니다.
- 입력은 Chrome의 디버거 인터페이스로 페이지에 보내므로 운영체제 수준의 입력이 아닙니다. 주소창, 확장 프로그램 메뉴, 운영체제의 파일 선택 창 같은 브라우저 바깥 화면은 조작하지 못합니다. 파일은 `setFiles`로 선택 창을 거치지 않고 지정합니다.
- `fill`은 `input`과 `change` 이벤트를 일으킵니다. 사용자가 이어서 그 입력란을 벗어나면 브라우저가 `change`를 한 번 더 일으킬 수 있습니다. `type`은 항상 끝에 덧붙입니다.
- `key`는 US 자판 기준입니다. 한글처럼 US 자판에 없는 글자는 `type`으로 글자를 삽입합니다.
- 한 번에 하나의 호스트만 서비스합니다. 서로 다른 Chrome 프로필 둘에 확장을 로드하면 먼저 연결한 프로필만 쓸 수 있습니다.
- 확장은 개발자 모드에서 폴더를 로드하는 방식으로만 설치합니다. 확장 스토어 배포는 하지 않습니다.

## 플랫폼별 차이와 한계

### macOS

- 창 id는 서버가 부여하며, 지역화된 앱 이름과 번들 ID로 앱을 찾습니다.
- 창 없이 메뉴 막대에만 있는 앱(Raycast, BetterTouchTool 등)은 `MenuBarAgent` 창에서 `desktop_find`로 찾아 조작합니다. 같은 내용의 창이 Space마다 있으므로 화면 위치마다 하나만 목록에 넣습니다.
- 다른 Space에 있거나 숨긴 창의 스크린샷은 마지막으로 그려진 모습이며, 결과에 그 사실을 적습니다. 한 번도 그려지지 않은 창은 찍을 수 없습니다.
- `background` 입력과 `bringHere`는 비공개 프레임워크(SkyLight)에 의존하므로 macOS 버전에 따라 쓸 수 없을 수 있습니다. `background`가 거절하는 입력은 위 「합성 입력」에 있습니다. 화면 공유와 iPhone 미러링의 `background` 입력은 실제 원격 화면에서 확인하지 않았습니다.
- Chromium·Electron 앱과 웹 영역의 글자 값은 `setValue`로 바꾸지 못하므로 `key`와 `type`을 씁니다. Chrome의 `<select>`가 메뉴 항목을 내놓지 않으면 점유로 클릭한 뒤 방향키와 Return으로 고릅니다.
- `press`는 시트나 다른 요소가 덮은 컨트롤을 누르지 않습니다. `menu` 없이 눌렀는데 메뉴가 열리면 메뉴를 닫고 선택지를 `detail`에 적습니다.
- 키 입력은 Secure Event Input이 켜져 있는 동안(비밀번호 필드에 포커스가 있거나 터미널의 보안 키보드 입력을 쓸 때) 이벤트 탭에 전달되지 않습니다. 이 구간의 키 입력은 감지하지 못합니다. 그래서 점유는 이 동안 시작하지도, 이어서 보내지도 않습니다(`secure_input`). 터미널의 Secure Keyboard Entry를 켜 둔 채로는 점유 단계를 쓸 수 없습니다. `A11Y_AUTOPILOT_ALLOW_SECURE_INPUT=1`이면 이 거절은 하지 않지만, 사용자의 키 입력은 여전히 감지하지 못합니다.
- 점유는 대상 앱을 앞으로 가져올 때 앱 자신의 접근성 요청(`AXFrontmost`)을 먼저 쓰고, 안 되면 LaunchServices(`open`)를 씁니다. 앞으로 가져온 뒤에는 앱의 `AXFocusedWindow`가 대상 창이 될 때까지 최대 1초 기다리며, 그동안 창을 다시 올립니다. 대상 창이 키 창이 되지 않으면 점유를 시작하지 않고 `activation_failed`로 실패합니다. 창 자신의 `AXFocused`는 AppKit이 키 창에도 false로 돌려주므로 쓰지 않습니다. 앱이 `AXFocusedWindow`를 알려 주지 않으면 대상 창이 그 앱의 맨 앞 창일 때만 `warnings`에 적고 이어서 보내며, 아니면 `activation_failed`로 실패합니다.
- 앞에 있던 앱을 되돌리는 방법도 같습니다. 번들이 없는 앱은 `AXFrontmost`만 시도합니다.
- `AXPress`는 앱 안에서 처리되는 시간만큼 걸립니다. AppKit 체크박스는 한 번에 약 100 ms가 듭니다.
- 요소의 이름은 `AXTitle`이고, 비어 있으면 `AXDescription`입니다. 입력 컨트롤은 둘 다 비어 있으면 연결된 레이블의 글자를 씁니다. 창 제목 막대의 단추는 앱의 언어와 상관없이 `close`, `minimize`, `zoom`, `full screen`이라는 이름으로 나옵니다. 그래도 이름이 없는 요소는 `role`과 `nth`로 찾거나 ref로 지정해야 합니다.

### Linux

- 세션의 종류는 환경 변수로 정합니다. `WAYLAND_DISPLAY`가 있으면 `DISPLAY`(XWayland)가 있어도 Wayland로 봅니다.
- 둘 다 없으면 서버와 `run` 명령은 시작할 때 systemd 사용자 관리자에 등록된 화면 변수를 한 번 읽어 씁니다. 그래서 컴포지터보다 먼저 뜬 서비스, SSH, 예약 작업에서 실행해도 지금 떠 있는 데스크톱을 조작합니다. 화면의 소켓에 실제로 연결될 때만 쓰며, 세션 버스에 systemd가 없는 격리 환경에서는 쓰지 않습니다. 찾지 못하면 접근성 도구만 쓸 수 있습니다. 서버가 시작된 뒤에 로그인한 데스크톱은 서버를 다시 시작해야 쓸 수 있습니다. gamescope처럼 화면 변수를 systemd에 등록하지 않는 세션에서는 `DISPLAY`를 직접 줍니다.
- `background` 입력은 Wayland에서는 접근성 동작으로 바꿀 수 있는 것만 되고, X11에서는 Openbox와 일부 툴킷에서만 그 밖의 입력도 됩니다(위 「background 입력(Linux)」). Qt에 별도 장치로 입력을 보내면 사용자의 포커스가 바뀌고 X 서버가 비정상 종료한 시험 결과가 있어서, Qt 창에는 보내지 않습니다.
- Wayland에서는 전역 입력 감시가 불가능해서 점유가 아닌 실행 중에는 사용자의 입력을 감지하지 못하고, Esc 두 번으로도 멈출 수 없습니다. X11의 감지에는 XInput2가 필요합니다.
- 콤보 상자를 `press`로 열면 사용자의 키보드를 가로챌 수 있으므로 거절합니다(Chromium 제외). `setValue`에 옵션 이름을 주거나 `press`에 `menu: ["옵션"]`을 붙이면 열지 않고 고릅니다. GTK 4와 Qt의 닫힌 콤보 상자는 이 방법으로도 고를 수 없어 거절합니다.
- 클릭, 드래그, `press`, Tab, Return, 단축키처럼 포커스를 옮길 수 있는 단계 뒤에는 포커스가 확정된 것을 확인하고 `key`와 `type`을 보냅니다. 일반 입력란 하나를 클릭했거나 창에 비밀번호 필드가 없으면 바로 보냅니다. 그 밖에는 같은 요소에 포커스가 250 ms 동안 머무는지 확인하므로 그만큼 늦어집니다. 앱이 그보다 늦게 포커스를 비밀번호 필드로 옮기는 경우는 막지 못합니다.
- 키보드 입력(`key`, `type`)을 보내기 전에 창의 접근성 트리에서 비밀번호 필드를 찾아 포커스가 있는지 확인합니다. 트리가 3000개 노드를 넘거나 읽는 데 1.5초가 넘게 걸려 전체를 확인하지 못하면 비밀번호 필드가 아니라고 말할 수 없으므로, 키보드 입력을 보내지 않고 실패합니다(X11은 `input_failed`, Wayland는 `secure_input`). 큰 웹 페이지가 그렇습니다. 키를 누르지 않는 `click`은 이 검사를 하지 않습니다.
- X11의 점유는 XTEST 확장이 필요합니다. 창은 `_NET_ACTIVE_WINDOW`로 활성화하고(창 관리자가 없으면 올리고 입력 포커스를 직접 줍니다), 요소를 클릭하는 좌표는 AT-SPI Component의 화면 좌표(extents)를 씁니다. 접근성 창에 맞는 X 창은 `_NET_WM_PID`와 창 제목, 위치로 고릅니다.
- X11과 XWayland에서 `_NET_WM_PING`을 지원하지 않는 창은 임시 키 코드가 부족하면 아무 글자도 보내지 않으며, 마지막 키를 보낸 뒤 매핑을 10초간 유지하므로 앱이 그보다 오래 멈춰 있으면 문자가 달라질 수 있습니다. 그 밖의 `key`와 `type`은 보내지만, 창이 입력을 처리한 것을 확인하지 못했다고 `warnings`에 적습니다.
- KDE Wayland의 점유는 KWin 스크립트로 창의 위치를 읽고 창을 활성화하며, 입력은 RemoteDesktop 포털로 보냅니다. `type`은 KWin과 libei의 글자 장치가 있어야 합니다(위 「글자 입력」). 점유가 끝난 뒤 포털 세션을 최대 3초 동안 열어 두고 이어지는 점유에 다시 쓰므로, 화면 공유 표시도 그만큼 늦게 꺼질 수 있습니다. 눌린 키와 단추는 점유가 끝날 때 바로 뗍니다.
- Umbriel의 점유는 컴포지터의 IPC 소켓으로 창을 다루고 가상 키보드·포인터 프로토콜로 입력합니다. 새로 앞으로 나온 창의 클릭 지점이 다른 창과 겹치면, 창을 여는 애니메이션이 끝나 대상 창이 실제로 그 자리에 그려졌는지 화면 캡처로 확인한 뒤 누릅니다. 이 확인은 처음 한 번만 하며 0.2초 안팎이 더 걸립니다. 확인하지 못하면 `occluded`로 거절합니다.
- Noctalia가 현재 Wayland 화면에서 실행 중이면 `desktop_info`는 Noctalia에서 잠금 상태를 읽습니다. 점유 중에도 입력을 보내기 전에 상태를 확인합니다. Noctalia가 응답하지 않으면 logind에서 잠금 여부를 확인하며, logind도 잠금을 알리지 않으면 입력을 받을 표면의 종류를 확인해 계속할지 결정합니다. 화면 잠금이나 polkit 인증 패널을 확인하면 추가 입력을 보내지 않습니다.

  Noctalia의 바, 런처, 패널은 접근성 트리에 나타나지 않습니다. 볼륨(`volume-up`), 밝기(`brightness-up`), Wi-Fi(`wifi-toggle`), 알림(`notification-dnd-toggle`)을 제어하거나 `panel-open <id>`, `settings-open`으로 패널과 설정을 열려면 `noctalia msg <command>`를 사용하세요. 전체 명령은 `noctalia msg --help`에서 확인할 수 있습니다.

- sway의 점유는 sway IPC(`SWAYSOCK`)로 창의 위치를 읽고 창을 활성화하며, 가상 키보드·포인터 프로토콜로 입력합니다. IPC 소켓이 지금 쓰는 컴포지터의 것이 아니면 창을 대상으로 점유하지 않습니다.
- GNOME과, 창의 위치를 알려 주지 않는 그 밖의 Wayland 컴포지터에서는 `display`를 대상으로만 점유합니다. 창의 위치를 모르므로 요소의 화면 좌표, 창 스크린샷의 좌표, 창 활성화를 쓸 수 없습니다. 접근성으로 하는 단계는 그대로 됩니다.
- 입력은 `LIBEI_SOCKET`이 가리키는 EIS, RemoteDesktop 포털, 가상 키보드·포인터 프로토콜 순서로 쓸 수 있는 것을 고릅니다(KWin과 Umbriel 제외). `LIBEI_SOCKET`으로 하는 입력은 실제로 확인하지 않았습니다.
- 프레임 녹화와 제스처는 Wayland에서 KWin과 Umbriel만 지원합니다.
- Java Swing 앱의 탭, 표, 트리 항목은 `perform`의 `select` 동작으로 고릅니다. `java.library.path`를 직접 제한하는 앱에서는 `install --java`가 동작하지 않을 수 있습니다. APT 계열에서의 설치는 확인하지 않았습니다.
- 접근성 버스가 알린 소켓 파일이 남아 있는데 연결을 거부하면, 다른 데스크톱 세션이 소켓을 교체한 뒤 종료했을 가능성이 있다고 안내합니다. `desktop_info`의 `capabilities.background`와 `a11y-autopilot status`에서도 같은 이유를 볼 수 있습니다. 데스크톱 세션에서 `systemctl --user restart at-spi-dbus-bus.service`를 실행한 뒤 `status`로 다시 확인하세요. 이미 실행 중인 앱은 접근성 트리에 다시 표시되도록 종료 후 다시 열어야 할 수 있습니다. 서버가 서비스를 자동으로 재시작하지는 않습니다.
- 서버가 접근성 버스에 연결하면 세션의 접근성(`org.a11y.Status`의 `IsEnabled`)을 켜고, 끝날 때 되돌리지 않습니다. 이미 실행 중인 앱이 트리를 내놓지 않으면 다음과 같이 다시 실행합니다.
  - Qt 앱: 환경 변수 `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`을 주고 실행합니다.
  - Chromium과 Electron 앱: 앱을 종료한 뒤 `desktop_open`으로 열거나 `--force-renderer-accessibility` 옵션으로 실행합니다.
- 동작 이름은 툴킷이 번역한 이름이 아니라 번역하지 않은 이름(`click`, `activate` 등)으로 보여 줍니다. `perform`은 두 이름을 모두 받습니다.
- 값은 Text 인터페이스(없으면 Value 인터페이스)에서 읽고, 4096자까지만 읽습니다.
- GTK 3 창은 툴킷의 접근성 캐시를 한 번에 요청해 읽습니다. 캐시 내용이 서로 맞지 않거나 창에 `GtkListBox`, `GtkTreeView`처럼 캐시에 자식이 없는 위젯이 있으면 요소를 묶음으로 나눠 읽습니다. Qt, Chromium, GTK 4 앱도 묶음으로 읽습니다.
- GTK 3 앱에서는 `desktop_run`이 `{role, name}` 대상을 찾을 때 쓰는 요소 목록을 호출 사이에 유지합니다. 앱이 보내는 변경 이벤트를 반영하고, 이벤트 없이 추가되는 요소가 있어서 실행마다 한 번 자식 수를 실제 창과 비교합니다. 이 목록은 후보를 찾는 데만 씁니다. 동작 직전의 역할·이름 확인과 `expect`는 항상 실제 창을 읽고, 찾지 못하거나 여럿이 맞으면 창을 새로 읽은 뒤 판정합니다. `desktop_observe`는 `diff`를 포함해 항상 실제 창을 읽습니다.
- 위 방식의 한계로, 버튼 안쪽의 라벨 위젯만 바뀌어 버튼 이름이 달라지면 GTK 3가 이벤트를 보내지 않습니다. 이 때문에 이름이 같아진 버튼이 새로 생겨도 `ambiguous`가 되지 않고, 원래 그 이름이던 버튼에 동작을 보낼 수 있습니다. `desktop_observe`를 호출하면 목록이 새로 만들어집니다.
- `insertText`는 툴킷마다 캐럿 위치가 달라서(GTK는 값을 설정한 뒤에도 0을 보고합니다) 기본으로 끝에 덧붙입니다. macOS도 같은 규칙을 씁니다. 캐럿이나 선택한 자리에 넣으려면 `at: "selection"`을 줍니다.
- 스크린샷 포털을 쓰는 경우는 KWin의 창 캡처가 실패했을 때와, GNOME처럼 창의 위치를 알 수 없는 Wayland 컴포지터에서 창을 찍을 때입니다. 화면(`display`)을 찍을 때는 쓰지 않습니다. KDE 포털 백엔드는 스크린샷 파일을 `~/Pictures`에 저장하며, 시험에서는 그 폴더가 없을 때 요청이 실패했습니다. 포털이 멈췄다면 `systemctl --user restart xdg-desktop-portal`로 복구할 수 있습니다.

## 측정 결과

### 모델을 포함한 전체 시간

GTK 3 시험 앱에서 체크박스 10개를 켜고 입력란 하나를 채운 뒤 결과를 확인하는 작업입니다. 사용자가 지시한 때부터 답을 받을 때까지의 시간이며, rogallyx의 격리 KWin 세션에서 쟀습니다. 에이전트는 omp 19.8.14의 Sonnet 5.5 low입니다. 매번 앱의 상태 파일로 결과를 확인했습니다.

| 방식 | 중앙값 | 범위 | 횟수 | 배율 |
| --- | ---: | ---: | ---: | ---: |
| 에이전트가 처음부터 계획(이전 버전 `39b1fe6`) | 18.3초 | 11.8~61.6초 | 5 | 1배 |
| 에이전트가 처음부터 계획(오류 메시지에 창 목록 추가) | 13.6초 | 11.6~14.9초 | 5 | 1.3배 |
| 에이전트가 저장한 계획을 `plan`으로 실행 | 7.0초 | 5.1~10.9초 | 5 | 2.6배 |
| 모델 없이 `a11y-autopilot run` | 0.032초 | 0.026~0.089초 | 20 | 570배 |

에이전트를 거치면 모델이 답을 만드는 시간이 대부분입니다. 저장한 계획의 실행 자체는 MCP 호출 한 번에 11~15 ms였습니다. 횟수가 적고 모델 응답 시간의 편차가 크므로 1.3배는 참고값입니다. 이전 버전의 61.6초에는 에이전트가 홈 폴더 전체에서 파일을 찾느라 쓴 47초가 들어 있습니다.

### macOS에서 저장한 계획의 재실행

Mac Studio의 AppKit 시험 앱에서 `if`와 `press`로 체크박스 10개를 켜고, `setValue`로 입력란 하나를 채웠습니다. 항목마다 `expect`로 실제 값을 확인했습니다. 같은 계획을 변경 전(`c35cf47`)과 변경 후에 번갈아 실행했고, 매번 시작 전에 앱을 초기화한 뒤 결과를 앱이 쓴 상태 파일로 확인했습니다.

| 실행 방식 | 변경 전 중앙값 (범위) | 변경 후 중앙값 (범위) | 버전당 횟수 |
| --- | ---: | ---: | ---: |
| `a11y-autopilot run`, 매번 새 프로세스 | 1.553초 (1.520~1.720초) | 1.544초 (1.498~2.095초) | 12 |
| 실행 중인 MCP 서버에 `desktop_run {plan}` 호출 | 1.395초 (1.338~1.506초) | 1.393초 (1.336~1.426초) | 12 |

변경 전 바이너리에 구간별 계측을 추가해 실행 방식마다 별도로 8회씩 쟀습니다. 아래 값은 구간별 중앙값입니다. 엔진의 실행 시간 바깥에서 프로세스 시작과 결과 전달 등에 쓴 시간은 위 비교에서 CLI 약 23 ms, MCP 약 2 ms였습니다.

| 구간 | CLI | MCP |
| --- | ---: | ---: |
| 대상 앱과 창 찾기 | 150 ms | 18 ms |
| 사용자 입력 감시 시작 | 18 ms | 1 ms |
| `if` 조건 10개를 실제 앱에서 확인 | 190 ms | 209 ms |
| 입력 대상의 이름과 역할 다시 확인 | 8 ms | 8 ms |
| 누르기 전 가림·비활성화 등 검사 | 34 ms | 37 ms |
| AppKit 응답을 기다린 `AXPress` 10회 | 1,053 ms | 1,058 ms |
| 입력란 값 설정 및 백엔드 확인 | 2 ms | 2 ms |
| `expect` 11개 확인 | 74 ms | 61 ms |

앱을 찾을 때 Quartz 목록에 없는 앱도 빠뜨리지 않도록 전체 검색을 유지하면서, NSWorkspace에서 얻은 앱의 정보를 제한된 수의 스레드로 동시에 확인합니다. 입력 단계 없이 같은 창만 찾는 별도 시험(각각 16회)에서 엔진 시간 중앙값이 CLI 129 ms에서 108 ms로, 이미 실행 중인 MCP 서버에서는 8.5 ms에서 4 ms로 줄었습니다. 전체 계획의 중앙값은 크게 달라지지 않았습니다. 시간의 대부분은 AppKit이 순차 `AXPress`에 응답하는 데 썼고, `expect`는 모두 첫 읽기에 맞아 추가 대기가 없었습니다. 누르기 순서, 앱 상태 검증, 사용자 개입 감지와 제한 시간은 그대로 유지했습니다.

별도로 설치된 MCP 서버를 써서 omp 19.8.14의 Sonnet 5.5 low가 저장한 계획 없이 같은 작업을 처음부터 수행하도록 했습니다. 새 세션 5회가 모두 앱 상태 파일 검증을 통과했고, 응답까지 중앙값 12.4초(6.8~15.6초)가 걸렸습니다.

### omp `computer`와 비교

같은 시험 앱에서 같은 작업을 omp 19.8.14의 `computer`와 이 서버로 번갈아 실행했습니다(`scripts/compare_computer.py`). `computer`는 모델 없이 JS Eval 안에서 바로 실행했고, 이 서버는 MCP 왕복 시간을 쟀습니다. macOS는 Mac Studio의 실제 데스크톱, X11(Openbox)과 KWin은 격리 세션입니다. 항목마다 7회(macOS에서 점유하는 항목과 시험 창을 앞에 두는 항목은 5회)씩 실행했습니다. 값은 성공한 실행의 중앙값(ms, `computer` → 이 서버)이고, 일부만 성공했으면 성공한 횟수를 괄호에 적었습니다.

| 작업 | macOS | 배율 | X11 | 배율 | KWin | 배율 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 창 찾기 | 27.5 → 26.2 | 1.0배 | 17.9 → 3.4 | 5.3배 | 18.8 → 7.0 | 2.7배 |
| 작은 창의 트리 읽기 | 42.1 → 6.8 | 6.2배 | 50.8 → 8.9 | 5.7배 | 56.4 → 9.0 | 6.3배 |
| 큰 창(목록 600행)의 트리 읽기 | 124 → 63.6 | 2.0배 | 256 → 14.2 | 18배 | 267 → 14.3 | 19배 |
| 이름으로 요소 찾기 | 44.0 → 4.6 | 9.6배 | 34.5 → 6.3 | 5.5배 | 33.4 → 6.3 | 5.3배 |
| 포커스가 있는 요소 읽기 | 25.7 → 8.0 | 3.2배 | 20.5 → 7.8 | 2.6배 | 19.1 → 11.2 | 1.7배 |
| 좌표에 있는 요소 읽기 | 28.9 → 3.9 | 7.4배 | 실패 → 3.2 | — | 실패 → 8.8 | — |
| 체크박스 10개 누르기 | 7,305 → 1,202 | 6.1배 | 105 → 6.6 | 16배 | 104 → 5.9 | 17배 |
| 계산기 버튼으로 곱셈 10개 | 45,415 → 7,581 | 6.0배 | 144 → 19.1 | 7.5배 | 141 → 18.8 | 7.5배 |
| 여러 종류의 단계를 섞은 계획 | 8,716 → 1,361 | 6.4배 | 423 → 11.8 | 36배 | 361 → 12.7 | 28배 |
| 조건과 반복이 있는 계획 | 6,834 → 1,118 | 6.1배 | 415 → 95.1 | 4.4배 | 409 → 101 | 4.1배 |
| 글자 값 넣기 | 623 → 14.1 | 44배 | 112 → 3.3 | 34배 | 114 → 4.1 | 28배 |
| 한글 `type`(점유) | 653 → 182 | 3.6배 | 409 → 15.0 | 27배 | 실패 → 57.8 | — |
| 서식 있는 붙여넣기 | 실패 → 346 | — | 실패 → 34.0 | — | 실패 → 213 | — |
| 팝업·콤보에서 고르기 | 703 → 111 | 6.3배 | 111 → 4.8 | 23배 | 98.9 → 5.1 | 20배 |
| 슬라이더 값 바꾸기 | 633 → 18.5 | 34배 | 115 → 3.5 | 33배 | 97.0 → 3.2 | 30배 |
| 메뉴 명령 실행 | 582 → 29.4 | 20배 | 33.0 → 5.6 | 5.9배 | 29.5 → 4.7 | 6.3배 |
| 좌표 클릭 | 562 → 172 | 3.3배 | 2,022 → 15.3 | 132배 | 실패 → 122 | — |
| 좌표 두 번 클릭 | 740 → 264 | 2.8배 | 5,308 → 17.0 | 313배 | 실패 → 128 | — |
| 오른쪽 클릭 메뉴에서 고르기 | 977 → 262 | 3.7배 | 실패 → 25.1 | — | 실패 → 138 | — |
| 드래그 | 766 → 798 | 0.96배 | 4,872 → 172 | 28배 | 실패 → 442 | — |
| 스크롤 | 758 → 199 | 3.8배 | 5,079 → 15.2 | 334배 | 실패 → 92.0 | — |
| 단축키 | 844 (1/5) → 159 | 5.3배 | 5,114 → 13.2 | 387배 | 실패 → 57.9 | — |
| 키 누르고 있기(200 ms) | 실패 → 375 | — | 4,889 → 213 | 23배 | 실패 → 257 | — |
| 두 키를 겹쳐 누르기(100 ms) | 886 (1/5) → 283 | 3.1배 | 3,581 → 114 | 31배 | 실패 → 139 | — |
| 제스처(호출 한 번) | 실패 → 805 | — | 실패 → 341 | — | 실패 → 508 | — |
| 제스처(호출을 나눠서) | 실패 → 1,773 | — | 실패 → 327 | — | 실패 → 530 | — |
| 창 스크린샷 | 99.6 → 16.7 | 6.0배 | 16.4 → 5.0 | 3.3배 | 실패 → 9.8 | — |
| 영역 확대 스크린샷 | 183 → 32.5 | 5.6배 | 20.8 → 7.0 | 3.0배 | 실패 → 18.9 | — |
| 모든 화면 스크린샷 | 148 → 80.4 | 1.8배 | 실패 → 11.7 | — | 실패 → 30.0 | — |
| 화면 좌표 클릭 | 1,163 → 622 | 1.9배 | 실패 → 43.6 | — | 실패 → 114 | — |
| 화면에서 `type` | 439 → 213 | 2.1배 | 실패 → 13.0 | — | 실패 → 36.3 | — |
| 화면 좌표 드래그 | 측정 안 함 | — | 실패 → 193 | — | 실패 → 447 | — |
| 화면에 표시 그리기 | 실패 → 102 | — | 실패 → 23.5 | — | 실패 → 34.4 | — |
| 클립보드 읽기·쓰기 | 29.2 → 0.25 | 117배 | 실패 → 3.7 | — | 실패 → 3.4 | — |
| 앱 열기 | 637 → 403 | 1.6배 | 실패 → 184 | — | 실패 → 150 | — |
| 파일 열기 | 1,455 → 412 | 3.5배 | 실패 → 186 | — | 실패 → 147 | — |
| 값이 바뀔 때까지 기다리기 | 354 → 368 | 0.96배 | 343 → 342 | 1.0배 | 336 → 348 | 0.97배 |
| `background` 클릭(직접 그린 화면) | 957 (4/7) → 188 | 5.1배 | 실패 → 43.5 | — | 실패 → 실패 | — |
| `background` 클릭(접근성 요소) | 935 (3/7) → 205 | 4.6배 | 실패 → 14.1 | — | 실패 → 48.5 | — |
| 직접 그린 화면 클릭(점유) | 541 (4/5) → 196 | 2.8배 | 384 → 11.1 | 35배 | 실패 → 90.9 | — |
| `background` 드래그(직접 그린 화면) | 실패 → 실패 | — | 실패 → 실패 | — | 실패 → 실패 | — |

- 100배가 넘는 항목은 X11의 좌표 클릭, 두 번 클릭, 스크롤, 단축키와 macOS의 클립보드입니다. X11의 네 항목은 `computer`가 점유를 시작하기 전에 사용자의 입력이 5초 동안 없었는지 확인하는 시간이 대부분입니다. 이 서버는 기다리지 않고 시작하며 사용자가 입력하면 멈춥니다.
- 나머지 항목은 앱과 툴킷, 디스플레이 서버가 쓰는 시간이 대부분이라 서버를 더 줄여도 100배가 되지 않습니다. AppKit 버튼은 한 번 누를 때 앱 안에서 약 108 ms를 쓰므로 체크박스 10개에는 1초가, 계산기 버튼 80번에는 7초가 넘게 걸립니다. 다음 버튼을 미리 누르면 앱이 처리하는 순서가 바뀔 수 있어서 앞의 버튼이 끝난 뒤에 누릅니다. 서로 독립인 체크박스 10개는 `unordered: true`로 약 0.1초에 누를 수 있습니다.
- 드래그는 앱이 끌어다 놓기를 확실히 받도록 이동 시간을 둡니다. macOS에서는 이 시간 때문에 `computer`보다 빠르지 않습니다. 제스처, 키 누르고 있기, 값 기다리기는 시험이 정한 시간이 대부분입니다.
- KWin의 `computer`는 화면 공유 포털의 허용 창에 답할 사람이 없는 격리 세션이라 캡처와 좌표 입력이 실패했습니다. 제스처와 서식 있는 붙여넣기는 omp가 승인을 받을 화면이 없는 실행이라 거절됐습니다. X11의 화면 단위 항목은 출력이 하나인 Xvfb에서 `computer`가 화면을 읽지 못해 실패했으며, 출력을 둘로 나누면 7회 모두 성공했습니다(모든 화면 스크린샷 24.9 → 10.6, 화면 좌표 클릭 332 → 51.6, 화면에서 `type` 80.2 → 11.8, 화면 좌표 드래그 359 → 195).
- macOS에서 `computer`가 실패한 단축키, 키 누르기, `background` 클릭은 직전의 합성 입력을 사용자의 입력으로 보고 멈춘 것이며, 따로 실행하면 성공할 수 있습니다.
- macOS에서 5회씩 잰 항목은 입력 뒤 첫 캡처의 대기를 200 ms에서 60 ms로 줄이기 전에 잰 값이라, 실제 시간은 더 짧을 수 있습니다. macOS의 화면 좌표 드래그는 재지 않았습니다.
- `background` 드래그의 시험 창은 X11에서는 접근성 정보가 없는 GTK 창이고 macOS에서는 끌기 시작점이 창 바탕이라, 두 도구 모두 아무것도 보내지 않고 거절했습니다. KWin의 직접 그린 화면은 점유하거나 비공개 데스크톱에서 열어야 합니다. `computer`는 `/dev/uinput`에 쓸 수 있고 KDE가 아닌 X11 데스크톱에서는 별도의 가상 포인터로 배경 입력을 보내지만, 격리 세션(Xvfb)에서는 이 방법을 쓸 수 없어 실패로 기록됐습니다.
- 화면(`display`)을 대상으로 하는 항목은 격리한 GNOME과 sway에서도 5회씩 실행해 모두 성공했습니다. GNOME은 스크린샷 104, 클릭 156, `type` 242, 드래그 467이고, sway는 각각 21.6, 127, 43.0, 437입니다. 두 환경의 `computer`는 포털 허용 창에 답할 사람이 없어 실패했습니다.

### `eab548e`와 비교

| 작업 | 환경 | 이전 | 이후 |
| --- | --- | ---: | ---: |
| 점유한 클릭 | X11 | 62.0 ms | 7.4 ms |
| 점유한 이동 | X11 | 41.4 ms | 4.3 ms |
| 점유한 `type` 100자 | X11 | 1,486 ms | 44.8 ms |
| 점유한 클릭 | KWin | 132 ms | 65 ms |
| 점유한 `type` 1,000자 | KWin | 29.8초 | 1.4초 |
| 점유한 `type` 1,000자 | Umbriel 0.1.0(입력기 없음) | 26.3초 | 4.5초 |
| 점유한 `type` 1,000자 | Umbriel 0.1.0(fcitx5) | 약 27초 | 14.3초 |
| 반복해서 점유한 클릭 | macOS | 535 ms | 98 ms |
| 창 스크린샷 | macOS | 28.9 ms | 6.3 ms |
| 응답하지 않는 앱이 있을 때 `desktop_windows` | macOS | 5,021 ms | 365 ms |
| 요소 800개인 GTK 4 창의 첫 `desktop_observe` | KWin | 2,258 ms | 206 ms |
| 웹 페이지의 마지막 요소를 이름으로 찾기 | Firefox | 464 ms | 270 ms |
| 웹 페이지의 마지막 요소를 이름으로 찾기 | Chromium | 842 ms | 510 ms |

접근성으로 하는 `press`, `setValue`, `desktop_observe`는 이전과 비슷합니다. 이미 툴킷이 답하는 시간에 가깝기 때문입니다. macOS의 순차 `press`는 덮인 컨트롤인지 확인하는 단계가 늘어 한 번에 약 5 ms 느려졌습니다.

### Umbriel 1.1.0에서 1,000자 입력

ROG Ally X의 격리한 헤드리스 세션(Umbriel 1.1.0, fcitx5 5.1.25, GTK 3.24.52)에서 각 문자열을 5회씩 입력했습니다. 디버그 빌드로 잰 `desktop_run`의 왕복 시간이며, 값은 중앙값(최소–최대, 초)입니다. 입력란의 실제 값으로 확인했으며, 표에 따로 표시한 두 경우를 제외하면 변경 전후 모두 5회 정확히 입력했습니다. fcitx5의 입력 모드는 각 호출의 전후에 같았습니다.

| 입력기 | 문자 구성 | 변경 전(`ffd505d`) | 변경 후 |
| --- | --- | ---: | ---: |
| 없음 | ASCII | 4.96 (4.33–6.47) | 4.71 (4.44–4.80) |
| 없음 | 한글 | 5.42 (4.50–5.57) | 4.30 (4.18–4.55) |
| 없음 | 혼합(ASCII·한글·이모지) | 6.05 (5.67–39.88) | 5.45 (5.40–5.61) |
| fcitx5 영문 모드 | ASCII | 13.94 (13.77–14.93) | 14.76 (14.18–15.27) |
| fcitx5 영문 모드 | 한글 | 14.70 (14.45–16.18) | 13.83 (13.72–14.78) |
| fcitx5 영문 모드 | 혼합 | 16.13 (15.07–17.22) | 14.76 (14.72–14.87) |
| fcitx5 한글 모드 | ASCII | 15.66 (15.09–18.84), 정확한 입력 0/5회 | 14.74 (13.82–18.21) |
| fcitx5 한글 모드 | 한글 | 14.98 (14.54–15.61) | 13.75 (13.69–14.00) |
| fcitx5 한글 모드 | 혼합 | 16.90 (15.96–17.63), 정확한 입력 0/5회 | 15.22 (14.90–15.31) |

fcitx5가 켜진 경우 16자마다 입력기 재전송을 기다리는 시간만 약 9.3초였습니다. Wayland의 동기화 응답으로는 fcitx5가 재전송을 마쳤는지 확인할 수 없으므로 이 대기는 줄이지 않았습니다. 포커스와 비밀번호 필드는 이전과 같이 글자마다 확인합니다.

### GTK 3 창의 이름 찾기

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

창 전체를 읽는 호출의 시간은 대부분 GTK가 요소 630개의 상태를 계산하는 시간입니다. 이름으로 여러 번 누르는 호출은 누를 때마다 대상 확인, 동작 유무 확인, 동작에 왕복이 따로 필요합니다.

## 검증 방법

GitHub Actions는 `main`에 푸시하거나 풀 리퀘스트를 열거나 갱신하면 Linux(Rust 1.99)와 macOS(Rust 1.100)에서 `cargo test --locked`와 `cargo clippy --locked --all-targets -- -D warnings`를 실행합니다. 실제 데스크톱이나 접근성 권한이 필요한 테스트는 실행하지 않습니다.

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
scripts/verify_live.py --scenario mac-parity      # macOS: 값 쓰기, 팝업, 가려진 컨트롤, 붙은 시트, 최소화한 창
scripts/verify_live.py --scenario mac-release     # macOS: 서버를 강제로 종료한 뒤 누르고 있던 키와 단추를 떼는지 확인
scripts/verify_live.py --scenario mac-occlusion   # macOS: 다른 창이 덮은 자리의 점유 입력을 occluded로 거절
scripts/verify_live.py --scenario calculator-background  # macOS: 앞에 있는 앱이 멈춘 상태에서 계산기에 background 입력
scripts/verify_live.py --scenario gesture         # 누른 채 캡처하고 방향을 바꾸는 제스처(Linux는 격리 세션에서 실행)
scripts/verify_input_policy.py --bin <바이너리>   # 비밀번호 필드 입력의 기본 거절과 허용(Linux는 isolated_x11.sh 안에서 실행)
scripts/benchmark_mac.py --baseline <이전 바이너리> --candidate <새 바이너리> --json <결과.json>  # macOS: 속도 비교

# Linux: 사용자의 화면에 창을 띄우지 않는 격리 세션에서 실행
/usr/bin/python3 scripts/verify_wayland_input.py --bin target/debug/a11y-autopilot                              # KDE Wayland 점유
/usr/bin/python3 scripts/verify_wayland_input.py --bin target/debug/a11y-autopilot --umbriel /절대/경로/umbriel  # Umbriel 점유
A11Y_WAYLAND_ROOT=<Arch 루트> /usr/bin/python3 scripts/verify_wayland_input.py --bin target/debug/a11y-autopilot --display-compositor gnome  # GNOME 화면 점유(sway도 가능)
scripts/isolated_x11.sh /usr/bin/python3 scripts/verify_live.py --scenario takeover                            # X11 점유
scripts/isolated_x11.sh /usr/bin/python3 scripts/verify_live.py --scenario gesture                             # 제스처(isolated_session.sh도 가능)
scripts/isolated_x11.sh /usr/bin/python3 scripts/verify_live.py --scenario virtual-tools                       # 모든 화면의 스크린샷 좌표, 붙여넣기와 클립보드 복원
scripts/isolated_x11.sh /usr/bin/python3 scripts/verify_x11_pointer.py target/debug/a11y-autopilot             # X11 창의 입력 영역에 따른 클릭
scripts/isolated_session.sh /usr/bin/python3 scripts/verify_tracking.py --binary target/release/a11y-autopilot
scripts/isolated_session.sh /usr/bin/python3 scripts/benchmark_linux.py --baseline <이전 바이너리> --candidate target/release/a11y-autopilot
/usr/bin/python3 scripts/verify_background_linux.py --session x11                                              # Linux background(wayland, xwayland도 가능)
/usr/bin/python3 scripts/verify_background_linux.py --session x11 --native                                     # X11의 별도 포인터와 키보드로 보내는 background
/usr/bin/python3 scripts/verify_private_session.py --bin target/release/a11y-autopilot                         # 비공개 데스크톱
scripts/isolated_session.sh /usr/bin/python3 scripts/verify_record.py                                          # 프레임 녹화와 오디오 녹음(KWin)
/usr/bin/python3 scripts/verify_record.py --umbriel /절대/경로/umbriel                                        # 프레임 녹화와 오디오 녹음(Umbriel)
/usr/bin/python3 scripts/verify_overlay.py --bin target/debug/a11y-autopilot                                   # 주석과 커서 표시
/usr/bin/python3 scripts/verify_overlay.py --umbriel /절대/경로/umbriel                                       # 주석과 커서 표시(Umbriel)
A11Y_ISOLATED_PORTALS=1 scripts/isolated_session.sh python3 scripts/verify_java.py --jdk <JDK 경로>             # Java 접근성(임시 HOME에서 실행)
```

- 실제 검증은 모두 서버를 stdio로 실행하는 MCP 클라이언트(`scripts/mcp_client.py`)를 통해 진행합니다. 시험 앱은 검증이 끝나면 종료합니다.
- `verify_tracking.py`는 GTK 3 시험 앱을 무작위로 바꾸면서(추가, 삭제, 이동, 이름 변경 등) `diff`가 실제 창과 같은지, 이름으로 찾은 결과(`not_found`, `ambiguous` 포함)가 맞는지 확인합니다. `--seed`로 재현하고, `--no-listbox`로 캐시를 한 번에 읽는 경로를 시험합니다.
- `verify_wayland_input.py`는 격리 세션을 스스로 만들어 GTK 3 시험 앱을 점유로 조작합니다. 요소와 스크린샷 좌표 클릭, 단추 종류, 드래그, 스크롤, 단축키와 누르고 있기, 유니코드 입력, 비밀번호 필드 거절, 다른 창이 앞으로 왔을 때의 중단, 앞에 있던 창의 복원을 확인합니다. Alacritty가 설치되어 있으면 접근성 요소가 없는 창을 스크린샷 좌표로 클릭하고 글자를 입력하는 것도 확인합니다. 사용자의 데스크톱, 클립보드, 포털 권한은 건드리지 않습니다.
- 격리한 Umbriel 1.1.0에서 점유 입력, 창과 화면 캡처, 녹화·녹음, 주석을 검증했습니다. Noctalia 5.8.0의 패널과 배경이 표시된 상태에서도 패널이 덮지 않은 창에 점유 입력을 보낼 수 있음을 확인했습니다.
- `verify_wayland_input.py --display-compositor gnome|sway`는 격리한 GNOME이나 sway에서 화면 캡처와 좌표 입력, 포털 승인, 배너와 금지 앱 검사를 확인합니다.
- `isolated_gnome.sh`와 `isolated_wlroots.sh`는 화면 없는 GNOME과 sway를 `bwrap` 안에서 실행하고 그 안에서 명령을 돌립니다. 컴포지터와 라이브러리는 `A11Y_WAYLAND_ROOT`가 가리키는, 패키지를 풀어 둔 Arch Linux 루트에서 읽습니다. `A11Y_ISOLATED_OUTPUTS`(1 또는 2)로 화면 개수를, `A11Y_ISOLATED_MONITOR`로 GNOME 화면의 크기를, `A11Y_ISOLATED_SCALE`(1 또는 2)로 sway 화면의 배율을 정합니다. 홈 폴더와 데스크톱 소켓은 이어받지 않습니다.
- `isolated_x11.sh`는 Xvfb(1280×800)와 Openbox, 별도 버스로 X11 세션을 만듭니다. `Xvfb`, `openbox`, `xauth`, `xprop`, `dbus-run-session`, `setsid`, `timeout`, `pidwait`가 필요하며, 설치하지 않고 풀어 둔 패키지 폴더를 쓰려면 `A11Y_X11_ROOT`로 지정합니다.
- `isolated_session.sh`는 가상 KWin 세션을 만듭니다. `A11Y_ISOLATED_PORTALS=1`이면 PipeWire와 KDE 포털도 그 안에서 실행하고, 이때 `A11Y_ISOLATED_SCALE`과 `A11Y_ISOLATED_OUTPUTS`로 화면 배율과 개수를 정합니다.
- `verify_record.py`는 X11에서는 `isolated_x11.sh` 안에서, macOS에서는 `--work-dir <절대 경로>`로 실행합니다. `verify_overlay.py`는 격리 세션을 스스로 만들며, `--x11`이나 `--umbriel <경로>`로 환경을 고릅니다. macOS에서는 사용자의 데스크톱에서 직접 실행합니다. 세 스크립트에 `--umbriel <경로>`를 지정하면 스크립트가 전용 런타임 디렉터리와 세션 버스를 만듭니다. 별도로 `dbus-run-session`을 실행하지 않습니다. `verify_private_session.py`는 `--compositor`로 `kwin`, `umbriel`, `Xvfb`를 고르고, `--idle`로 60초 뒤의 종료까지 확인합니다.
- `compare_computer.py --platform mac|x11|kwin`은 같은 작업을 omp의 `computer`와 이 서버로 실행해 시간을 비교합니다. `bun`과 omp SDK가 필요하며, 준비 방법은 파일 머리의 설명에 있습니다.
- `survey_apps.py --out <경로>`는 설치된 앱이 접근성 요소를 얼마나 내놓는지와 캡처가 되는지를 조사합니다. 컨트롤은 조작하지 않습니다. `--running-only`는 실행 중인 앱만, `--launch`는 앱을 하나씩 열어 조사합니다. Linux에서는 `isolated_session.sh` 안에서 임시 `HOME`과 XDG 폴더로 실행합니다.
- `guard` 시나리오는 계산기와 시험 앱을 잠깐 맨 앞으로 가져온 뒤 원래 앱을 복원하므로 기본 실행에 포함하지 않습니다.
- `calculator-background`, `mac-parity`, `mac-release`, `mac-occlusion`, `gesture`, `virtual-tools` 시나리오는 `--scenario`로 지정할 때만 실행합니다.
- `takeover`와 `takeover-guard` 시나리오는 시험 앱을 맨 앞으로 가져오고 포인터를 움직이며 키를 보내므로 기본 실행에 포함하지 않습니다. 실행하는 동안에는 마우스와 키보드를 만지지 않습니다. 사용자의 입력은 점유를 멈추게 하므로(`user_intervened`) 시나리오가 실패합니다. Linux의 `takeover`는 X11 세션에서 시험 앱(GTK3)을 띄워 실행하며, 배너와 포인터 확인에는 `xdotool`이 필요합니다. 없으면 그 확인만 건너뜁니다.
- Linux에서는 시스템 python3(`/usr/bin/python3`, python-gobject와 GTK 3 필요)로 시험 앱을 띄우고 세션 환경 변수를 넘겨야 합니다. 스크린샷 확인을 빼려면 `--no-screenshot`을 씁니다. KDE Wayland에서 스크린샷 확인까지 통과하려면 시험에 쓰는 바이너리로 먼저 `install`을 실행합니다. 하지 않으면 확인 창 때문에 포털 오류가 나며, 스크립트는 이를 문서화된 동작으로 처리합니다.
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
  plans.rs, plans/        desktop_run 계획의 저장과 재실행
  cli.rs                  모델 없이 저장한 계획을 다루는 `run`, `plans`
  tools.rs                도구 목록과 호출, 결과 포장
  tools/
    schema.rs             tools/list에 싣는 설명과 JSON Schema
    args.rs               인자 검사
    desktop.rs            desktop_* 도구 실행과 결과 형식
    gesture.rs            desktop_run, desktop_gesture, desktop_control
    apps.rs               desktop_apps, desktop_open
    record.rs             desktop_record
    annotate.rs           desktop_annotate
  image.rs                픽셀 자르기·축소와 PNG 변환
  cancel.rs               취소 토큰
  lock.rs                 프로세스 간 입력 잠금(flock)
  keys.rs                 키 조합(`cmd+shift+g`) 파서
  banner.rs               점유 배너 자식 프로세스(시작, ready 대기, 종료)
  roles.rs                역할 어휘 통일
  safety.rs               금지 앱 정책
  policy.rs               환경 변수로 정하는 입력 정책
  release_guard.rs, release_guard/  서버가 죽었을 때 누르고 있던 키와 단추를 떼는 도우미
  engine/                 플랫폼과 무관한 엔진
    mod.rs                창 등록, 관찰, diff
    plan.rs               계획 모델과 파서(오류에 경로를 적음)
    plan/                 분기·반복·변수(flow.rs)와 제스처(gesture.rs)의 파서
    run.rs                계획 실행, 대상 해석, 신원 확인, 조건 대기
    run/                  분기·반복·변수(flow.rs), 포커스 추적(focus.rs), 제스처(gesture.rs), 붙여넣기(paste.rs), 독립인 항목의 동시 실행(unordered.rs)
    held.rs               여러 호출에 걸친 제스처와 제어 유지
    settle.rs             입력 뒤 첫 읽기 전에 앱의 반영을 기다리기
    handles.rs            창·요소·스크린샷 id의 형식
    record.rs             프레임 녹화와 시스템 오디오 저장
    find.rs               요소 찾기와 창 조건
    menu.rs               메뉴 막대 나열과 메뉴 항목 고르기
    capture.rs            창·화면·영역 스크린샷
    frames.rs             스크린샷 frame과 좌표 변환
    refs.rs               ref 표
    tracked.rs            호출 사이에 유지하는 요소 목록(대상 후보 찾기)
    tree.rs               트리 수집과 텍스트 출력
    tests.rs              가짜 백엔드로 하는 엔진 테스트
  overlay/                주석과 커서 표시: 표시 목록과 편집(scene.rs), 그리기(raster.rs), 표시용 자식 프로세스(child.rs, lifecycle.rs)
  private/                비공개 데스크톱(Linux): 컴포지터 실행과 종료(process.rs), 안쪽 서버와의 통신(rpc.rs)
  backend/
    mod.rs                Backend trait과 공통 타입
    takeover.rs           합성 입력 세션(점유, background) trait과 오류
    x11_logic.rs          X 서버 없이 시험하는 X11 논리(세션 종류, 키심, 키 매핑, 창 고르기)
    clipboard_process.rs  클립보드를 맡는 별도 프로세스와의 통신과 정리
    fake.rs               테스트용 메모리 백엔드
    macos/
      ax.rs, ax/events.rs, apps.rs  AX FFI, 변경 알림, 앱 탐색
      value.rs, action_safety.rs    값 쓰기와 확인, 누르기 전 검사
      wake.rs             Chromium·Electron 등의 접근성 켜기
      input.rs            입력 감시(이벤트 탭)
      synth.rs, release_guard.rs    합성 이벤트 만들기, 뗄 키와 단추 기록
      takeover.rs, background.rs  점유, 창에만 보내는 입력
      remote_screen.rs, spaces.rs   화면 공유와 iPhone 미러링, Space 이동
      capture.rs, clipboard.rs, launch.rs  캡처, 클립보드, 앱 목록과 실행
      stream.rs, audio.rs, power.rs  프레임 녹화, 시스템 오디오, 화면 절전 상태
      banner.rs, banner/worker.rs, overlay.rs  배너 창과 그 프로세스, 주석과 커서 창
    linux/
      atspi.rs, atspi/    AT-SPI D-Bus 클라이언트, 변경 이벤트, 트리 스냅숏, 텍스트와 좌표, 항목 선택
      background.rs, background/  접근성 동작으로 하는 background 입력
      exported_menu.rs    D-Bus로 내보낸 메뉴(KDE, GTK)
      stream.rs, audio.rs, overlay.rs  프레임 녹화, 시스템 오디오, 주석과 커서 창
      wake.rs             세션의 접근성 켜기
      session_env.rs      화면 변수 없이 시작했을 때 사용자의 데스크톱 찾기
      native.rs           접근성에 없는 창을 찾아 접근성 창과 맞추기
      password.rs         비밀번호 필드 찾기
      portal.rs, permission_store.rs  스크린샷 포털과 앱 ID 등록, 포털 권한 저장소
      desktop_apps.rs     앱 목록과 실행
      clipboard.rs, clipboard/  클립보드(X11, Wayland)
      x11.rs, x11/        X11 창 목록, 점유, 입력 감시, 캡처, 별도 포인터와 키보드로 하는 background 입력(background.rs, background/)
      wayland.rs, wayland/  Wayland 창 목록과 점유(kwin.rs, umbriel.rs, sway.rs), 화면 정보와 캡처(outputs.rs, capture.rs, pipewire.rs), RemoteDesktop 포털(remote.rs), 글자 입력(ei.rs), 누르고 있는 입력(held_input.rs), 사용자 입력 감지(activity.rs, idle.rs), 배너
      banner.rs           X11 배너 창과 배너 글자 그리기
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
    tools/screenshot.rs   browser_screenshot
    fake.rs               테스트용 가짜 확장
  setup/                  install, uninstall, status 명령(Linux: 데스크톱 항목과 권한 저장, Java 연결, macOS: 권한 확인, 두 플랫폼: Chrome 호스트 매니페스트)
assets/                   Java 접근성을 켜는 에이전트(소스와 jar)
extension/                Chrome 확장(MV3, 번들러 없는 ES 모듈)
tests/
  stdio.rs                실제 바이너리를 stdio로 띄우는 테스트
  browser_relay.rs        호스트와 MCP 서버를 실제 프로세스로 띄우는 브라우저 릴레이 테스트
  fixtures/               시험 앱(AppKit, GTK 3, GTK 4, Qt, Java, 웹 페이지), 합성 키 입력 도구, 화면 상태 조회 도구(커서, 배너 창), 브라우저 릴레이 시험 페이지
scripts/
  mcp_client.py           최소 MCP 클라이언트
  verify_live.py          실제 데스크톱 검증
  verify_tracking.py      무작위 변경과 실제 창 대조(Linux)
  verify_wayland_input.py 격리한 KWin·Umbriel·GNOME·sway 세션에서 점유 검증(Linux)
  verify_x11_pointer.py   X11 창의 입력 영역과 가림 검증(Linux)
  verify_input_policy.py  비밀번호 필드 입력 정책 검증
  verify_background_linux.py  background 입력 검증(Linux)
  verify_private_session.py   비공개 데스크톱 검증(Linux)
  verify_java.py          Java 접근성 검증(Linux)
  verify_record.py        프레임 녹화와 오디오 녹음 검증
  verify_overlay.py       주석과 커서 표시 검증
  survey_apps.py          설치된 앱의 접근성과 캡처 조사
  benchmark_linux.py      두 바이너리의 속도 비교(Linux)
  benchmark_mac.py        두 바이너리의 속도 비교(macOS)
  compare_computer.py, compare_computer.js  omp computer와 속도 비교
  isolated_session.sh     가상 KWin과 별도 버스로 명령 실행(Linux)
  isolated_x11.sh         Xvfb·Openbox와 별도 버스로 명령 실행(Linux)
  isolated_gnome.sh       화면 없는 GNOME에서 명령 실행(Linux)
  isolated_wlroots.sh     화면 없는 sway에서 명령 실행(Linux)
  verify_browser.py       Chrome for Testing과 확장으로 하는 브라우저 릴레이 검증
```

## 라이선스

MIT 라이선스입니다. 전문은 [LICENSE](LICENSE)에 있습니다.
