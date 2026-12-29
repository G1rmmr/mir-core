# MIR 스크립팅 API

## Rust 스크립트 만들기

에셋 탐색기에서 새 Rust 스크립트를 만들고 인스펙터에서 엔티티에 연결한다. 시스템은 **도구 → 사용자 컴포넌트 및 시스템**에서 대상 컴포넌트를 고른다. 엔티티 템플릿은 `on_fixed_update`, 시스템 템플릿은 `on_update`와 필요한 `use`를 제공한다. 두 콜백은 같은 파일에 정의할 수 있다. IDE 편집본의 Cargo 작업 공간에는 Play와 같은 게임 SDK가 포함된다.

rust-analyzer가 연결된 VS Code·Cursor에서는 `game.number(`처럼 함수 호출을 시작하면 작은 안내창이 현재 인수, 인수 타입, 반환 타입과 영어 설명을 표시한다. Zed에서는 괄호 안에서 명령 팔레트의 **Show Signature Help**로 같은 정보를 볼 수 있다. Zed에서 자동으로 표시하려면 편집기의 `auto_signature_help` 설정을 켠다. `game.` 뒤의 자동완성이나 함수 위의 마우스 도움말에서도 설명을 볼 수 있다.

```rust
use mir_script::prelude::*;

/// Move the entity horizontally at four world units per second.
pub fn on_fixed_update(game: &mut Game) {
    game.move_by(game.move_x() * 4.0 * game.dt(), 0.0, 0.0);
}
```

Rust 스크립트를 작성하는 컴퓨터에서는 Rust와 `wasm32-unknown-unknown` 타깃을 설치한다. rustup을 사용할 때는 `rustup target add wasm32-unknown-unknown`을 한 번 실행한다. 편집기는 표준 rustup 경로와 PATH에서 rustc를 찾는다. 다른 도구 체인은 `MIR_SCRIPT_RUSTC`에 컴파일러 경로를 지정할 수 있다. IDE 편집본을 적용한 뒤 Play를 다시 시작하면 변경된 코드가 실행된다. 게임 내보내기는 현재 프로젝트의 소스에서 모듈을 빌드해 패키지에 포함한다. 배포된 게임은 컴파일러 설치 없이 실행된다.

### 증분 Wasm 빌드

CLI 빌드와 프로젝트 패키징은 `.mir/cache/rust-v1/`에 게임 SDK와 각 Rust 스크립트의 최근 성공 산출물을 보관한다. 소스·SDK·생성 래퍼·대상·컴파일 옵션·실제 Rust 도구 체인 지문이 같으면 해당 모듈을 재사용한다. 스크립트 한 파일만 수정한 경우 다른 Wasm 모듈과 SDK는 다시 컴파일하지 않는다. PNG 변경만으로는 rustc를 호출하지 않는다. 이 캐시는 프로젝트 입력이나 게임 패키지에 포함되지 않으며 필요하면 빌드를 중지한 상태에서 해당 캐시 폴더만 삭제해 전체 빌드를 수행할 수 있다.

빌드 JSON 보고서의 `rust_build.rustc_invocations`는 SDK 및 게스트 컴파일 호출 수, `rust_build.sdk_reused`는 SDK를 다시 만들 필요가 없었는지, `guests.<path>.reused`는 개별 모듈 재사용을 표시한다. 손상되었거나 키가 일치하지 않는 항목은 다시 컴파일한다. 실패하거나 취소된 패키지 빌드는 캐시 변경을 공개하지 않는다. 실제 도구 체인 위치를 확인할 수 없는 사용자 지정 `MIR_SCRIPT_RUSTC` 래퍼는 잘못된 재사용을 막기 위해 전체 컴파일한다.

### 콜백과 상태

엔진이 매 고정 틱에 활성 시스템을 선언 순서로 호출하고, 그 뒤 각 엔티티의 스크립트를 호출한다. `Game`은 현재 틱의 입력과 엔진에 요청할 동작을 제공한다. 엔티티 스크립트의 상태는 인스턴스마다 따로 저장된다. 시스템 인스턴스의 상태는 그 시스템이 처리하는 엔티티 사이에 공유된다. Stop이나 씬 재진입 시 상태가 초기화된다.

| 메서드 | 사용처 |
|---|---|
| `dt`, `move_x`, `move_y`, `jump`, `dash`, `action` | 틱 시간과 기본·사용자 입력 |
| `clicked`, `clicked_button`, `entity`, `events` | UI 클릭, 현재 엔티티 ID, 이 콜백에 전달된 이벤트(입력 변경, 목표·도전과제, 발판·문, 센서·충돌, 신호, 생성·제거, 사용자 이벤트) |
| `move_by`, `set_velocity` | 로컬 이동과 2D 속도 예약. 축별 값은 유한해야 하고 절댓값은 1000 이하다. |
| `state`, `set_state` | 인스턴스의 숫자 상태 슬롯 0–31 읽기와 쓰기 |
| `number`, `boolean`, `text`, 대응하는 `set_*` | 시스템이 처리하는 엔티티의 타입 지정 컴포넌트 필드 읽기와 쓰기. `enum`과 사운드 `asset` 필드는 `text`로 읽고 쓰며, 사운드 필드에 빈 문자열을 쓰면 비운다. |
| `vec2`, `color`, `entity_field`, `asset`, 대응하는 `set_*` | 구조 타입 필드 읽기와 쓰기. 비어 있는 참조는 `None`이다. |
| `len`, `set_len`, `number_at`, `boolean_at`, `text_at`, `entity_at`, `asset_at`, 대응하는 `set_*` | 목록 필드의 길이와 항목. `set_len`으로 늘린 항목은 0, `false`, 빈 문자열, 첫 선택지, 빈 참조로 시작한다. `number_at`은 `vec2`와 `color`의 성분도 읽는다. |
| `has_component`, `add_component`, `remove_component` | 시스템이 처리하는 엔티티의 컴포넌트 확인·추가·제거. 추가하면 스키마 기본값을 사용한다. |

잘못된 선택지나 범위를 벗어난 값을 쓰면 해당 시스템 콜백의 변경 전체가 거부된다. 원래 API만 쓰는 스크립트는 그 자리에서 꺼지고, 생명주기 콜백이나 `mir_v2` 호출을 쓰는 스크립트는 연속 실패 한도에 닿을 때 꺼진다. `entity` 필드에 저장된 엔티티가 실행 중에 사라져도 값은 남고, `position` 같은 조회가 `None`을 돌려준다.

SDK는 고정 크기 상태와 복사 가능한 엔티티 ID를 제공한다. 게임 코드가 월드나 엔티티의 소유권을 관리할 필요가 없다. 스크립트 한 파일 안에 순수 함수·구조체·인라인 모듈을 정의할 수 있다. 빌드는 `no_std`이며 안전한 Rust, 문서 주석과 기본 derive를 지원한다. 외부 파일 모듈, 함수형 매크로, 빌드 스크립트와 외부 크레이트는 지원 범위에서 제외한다. 모듈당 바이트 상한은 256 KiB다. 인스턴스당 선형 메모리 2 MiB, 콜백당 연료 200,000, 콜백당 명령 256개가 기본값이며 [스크립트 한도](#스크립트-한도)에서 올릴 수 있다. 실행에 실패하면 해당 콜백에서 예약한 변경을 폐기하고 콘솔에 스크립트 경로와 오류를 표시한다. [영어 SDK API 원문](../../crates/mir-script/src/lib.rs)

발판은 스크립트 이동을 적용한 뒤 물리 이동 직전에 두 스프라이트의 XY 겹침을 샘플링합니다. 겹침이 바뀐 틱에 `PressurePlateEntered` 또는 `PressurePlateExited`가 한 번 발생합니다. `Event::plate()`와 `Event::player()`에서 두 UUID를 읽습니다. 문의 통행 상태가 바뀌면 `DoorOpened` 또는 `DoorClosed`가 발생하고 `Event::door()`로 문 UUID를 읽습니다. 스크립트는 이 결과 이벤트를 다음 고정 콜백에서 한 번 받습니다. 스크립트가 보낸 신호와 사용자 이벤트도 같은 방식으로 다음 틱에 한 번 전달됩니다. 승리 후 점프로 발판 방을 재시작하면 엔티티와 시스템 스크립트 상태 슬롯이 다시 초기화됩니다.

### 규칙과 로직 그래프의 씬 대상

규칙과 로직 그래프는 현재 씬에 선언된 엔티티와 이 월드에 들어올 수 있는 영속·추가 씬 엔티티를 UUID로 참조할 수 있다. 힘이나 조명 상태를 직접 바꾸는 액션은 대상이 활성 상태일 때 적용된다. 사용자 이벤트는 다음 틱에 전달되며, 대상 UUID를 생략하면 브로드캐스트한다.

영속 엔티티와 추가 씬에는 카메라, UI 컨트롤, 조명을 둘 수 있다. 활성 행의 첫 번째 주 카메라가 기본 뷰를 맡으며 주 카메라가 없으면 첫 번째 활성 카메라를 사용한다. 스크립트가 지정한 추적 대상은 활성 상태인 동안 우선한다.

### 네이티브 게임 저장

`mir.project.toml`의 `settings.save`에서 저장할 데이터와 현재 스키마 버전을 선언한다. 아래 UUID는 프로젝트에 이미 등록된 변수, 테이블, 프리팹 UUID로 바꾼다.

```toml
[settings.save]
version = 1
variables = ["10000000-0000-4000-8000-000000000001"]
tables = ["10000000-0000-4000-8000-000000000002"]
components = ["Inventory"]
prefabs = ["10000000-0000-4000-8000-000000000003"]
```

- **F6**은 현재 슬롯에 쓰고 **F9**는 읽는다. 네이티브 플레이어를 다시 실행하면 같은 슬롯을 연다. `--save-slot slot2`처럼 이름을 지정할 수 있다. 기본 경로는 사용자별 게임 데이터의 `saves/<프로젝트 UUID>/slot-default`다. `--checkpoint-dir`만 지정하면 해당 경로를 슬롯으로 사용하고, 이름도 지정하면 그 아래의 `slot-<이름>`을 사용한다.
- 슬롯은 현재 씬, 선택한 게임 변수·테이블, 현재 월드에서 복원되는 엔티티의 선택 컴포넌트, 영속 프리팹을 기록한다. 영속 프리팹은 생성된 인스턴스와 자식의 ID·변환·속도를 유지하며 씬 사이를 이동한다. 디스크에서 읽을 때 컴포넌트는 지정한 타입만 복원한다. 가변 스크립트 메모리와 런타임 타이머는 저장 대상에서 제외되므로 재개에 필요한 데이터는 선언한 변수·테이블·컴포넌트에 둔다.
- 이미 시작한 엔티티 및 시스템의 시작 콜백은 같은 씬을 복원할 때 반복 실행되지 않는다. 플레이어는 저장을 읽을 때 씬의 반복 배경음을 시작하고 일회성 자동 재생은 건너뛴다. 디렉터 시퀀스 및 로직 그래프는 기존 큐·노드 ID로 진행 위치를 복구한다. 게임이 나중에 같은 보상을 다시 부여할 수 있는 경우에는 지급 여부도 저장 데이터에 기록한다.
- 슬롯은 입력을 누적하지 않아 플레이 시간이 길어져도 저장할 수 있다. 파일 하나의 크기 한도는 8 MiB다. 기존 `save_game_progress` 프로젝트는 기존 변수·테이블 저장을 계속 사용한다. 입력 재생은 검증과 디버깅에 사용하며 재생 체크포인트에는 360,000틱과 65,536개 입력 구간 한도가 있다. 새 진행 슬롯의 기본 경로는 기존 체크포인트 경로와 독립적이다.
- 쓰기 도중 종료되면 읽을 수 있는 가장 최근 A/B 저장본에서 재개한다. 활성 저장본이 모두 손상된 경우 플레이어는 기존 파일을 같은 폴더의 `damaged-<UUID>`에 보관하고 빈 슬롯으로 시작한다. 기본 폴더와 명시적 폴더 모두 같은 정책을 쓰며 창 제목과 표준 오류 출력에 알린다. 호환되지 않는 버전 또는 읽기 권한이 없는 파일은 보존하며 진단을 출력한다.

변수 ID를 바꾸고 버전을 2로 올리는 프로젝트는 다음 단계로 이전할 수 있다. 빈 단계도 허용하므로 필드 추가처럼 기존 키를 바꿀 필요가 없으면 `from`만 넣는다. `rename_tables`, `rename_columns`, `rename_components`, `rename_fields`, `rename_scenes`도 지원한다. 열과 필드의 이름 변경 규칙은 테이블·컴포넌트 이름 변경을 적용한 뒤의 키로 찾는다. 새 항목에는 현재 기본값이 적용되고, 프로젝트에서 제거된 항목은 다음 저장에서 빠진다. 타입이 바뀌는 값에는 새 필드 ID나 이름을 사용한다. 영속 프리팹의 저장 호환성을 유지하려면 프리팹과 자식 노드의 ID 및 순서를 유지한다.

```toml
[settings.save]
version = 2
variables = ["10000000-0000-4000-8000-000000000004"]

[[settings.save.migrations]]
from = 1
rename_variables = { "10000000-0000-4000-8000-000000000001" = "10000000-0000-4000-8000-000000000004" }
```

### 게임 UI 포커스와 글꼴

네이티브 플레이어에서 `button`과 `text_field`를 씬에 선언하면 포인터와 Tab·Shift+Tab이 같은 컨트롤 목록을 사용한다. 탭 순서는 씬의 엔티티 선언 순서다. 일반 게임 화면에서 바인딩되지 않은 게임패드 Select(View) 버튼을 누르면 첫 컨트롤에 포커스를 주고, 다시 누르면 포커스를 해제한다. 플레이어가 UI에 포커스를 둔 동안 방향키나 게임패드 방향 버튼으로도 이동할 수 있다. 포커스가 있는 컨트롤은 다른 색으로 표시된다.

`text_field`에 포커스를 주면 그 필드의 ID가 클릭 입력으로 한 번 들어온다. 스크립트는 `game.input_text()`로 확정된 텍스트를 받아 게임 상태에 적용하고 `game.set_ui_text(field, text)`로 표시한다. 조합 중인 텍스트는 플레이어 화면의 필드에만 표시된다. Esc로 포커스를 해제하면 조합 입력을 취소하고, 글자 키를 게임 입력에 다시 쓸 수 있다. 필드 내 삭제를 구현하려면 `Backspace`나 `Delete`에 게임 액션을 연결한다.

프로젝트가 UI에 사용할 글꼴은 `mir.project.toml`에 선언한다. 빌드는 지정한 파일을 패키지에 넣는다. 첫 번째 글꼴이 기본이고, 필요한 글리프는 패키지에 포함된 다른 글꼴로 보완한다. 네이티브와 브라우저는 글꼴을 지정한 프로젝트에 같은 문자 조판기를 사용한다. 기존 프로젝트의 빈 글꼴 목록은 플랫폼별 글꼴을 사용한다.

~~~toml
[settings]
ui_fonts = ["assets/fonts/latin.ttf", "assets/fonts/korean.otf"]
~~~

### 고정 틱 입력

`game.action("fire")`는 누르는 동안 참이다. `game.pressed("fire")`는 누른 첫 틱, `game.released("fire")`는 뗀 첫 틱에 참이다. 한 틱 안의 여러 콜백에서 같은 변화를 읽을 수 있다. `on_stop`은 중립 입력을 받는다. 사용자 동작 이름은 프로젝트의 입력 설정에 먼저 등록한다. 동작 이름은 UTF-8 256바이트까지 받으며, 더 긴 이름은 미선언 이름처럼 0을 돌려주지 않고 콜백을 중단한다(`mir_v1`의 `action`과 같은 규칙).

| 목적 | 메서드와 값 |
| --- | --- |
| 동작 세기 | `axis(name)`은 디지털 입력이면 1, 미선언이면 0이다. 스틱 방향 바인딩은 데드존을 통과한 방향의 세기를 돌려준다. 부호를 가진 이동에는 `move_x()`와 `move_y()`를 쓴다. |
| 포인터 | `pointer()`는 화면 왼쪽 위 [0, 0]부터 오른쪽 아래 [1, 1]까지다. `pointer_world()`는 틱 시작 시점의 2D 카메라와 기록된 화면 비율을 사용한다. 위치를 알 수 없으면 `None`이다. |
| 마우스 | `mouse_button(i)`, `mouse_pressed(i)`, `mouse_released(i)`는 왼쪽·오른쪽·가운데·뒤로·앞으로 순서로 0~4를 받는다. `wheel()`은 이번 틱에 누적된 가로·세로 스크롤 줄 수다. |
| 게임패드 | `pad_connected(slot)`으로 0~3번 슬롯을 각각 확인한다. `pad_axis(slot, i)`의 0~3은 왼쪽 X·Y, 오른쪽 X·Y다. 오른쪽과 위쪽이 양수다. 데드존 적용 전 값이므로 조준 임계값은 스크립트에서 정한다. |
| 패드 진동 | `game.rumble(slot, strong, weak, duration_ms)`로 0~3번 로컬 패드에 진동을 요청한다. 강도는 0~1, 지속 시간은 최대 5000ms로 제한된다. 지속 시간 또는 두 강도가 0이면 정지한다. 반환값은 장치 연결과 무관하게 요청 수락 여부를 뜻한다. |
| 패드 버튼 | `pad_button(slot, i)`, `pad_pressed(slot, i)`, `pad_released(slot, i)`는 표준 버튼 0~16을 읽는다. 예를 들어 아래쪽 버튼은 0, 오른쪽 트리거는 7이다. 패드를 분리하면 다른 슬롯을 당기지 않고 직전 버튼의 뗌을 한 틱 보고한다. |
| 터치 | `touch(i)`는 0~7번 슬롯을 조회한다. 빈 슬롯은 `None`이다. `TouchPoint`의 `id`는 접촉 동안 유지되고 `position`은 정규화 좌표다. `phase`는 Start, Move, End, Cancel, Tap 중 하나다. |
| 터치 월드 좌표 | `touch_world(i)`는 슬롯 0~7의 `Option<[f32; 2]>`를 돌려준다. 포인터가 없어도 각 접촉을 해당 위치의 최상단 2D 카메라로 변환한다. 비어 있거나 잘못된 슬롯, 레터박스 여백, 클립 밖은 `None`이다. |
| 텍스트 | `input_text().as_str()`은 해당 틱의 확정 텍스트를 UTF-8 최대 64바이트로 돌려준다. 조합 중인 입력은 제외된다. 독립 플레이어는 이 임포트를 쓰는 게임에서만 입력기(IME)를 켠다. macOS에서 입력기가 조합하는 동안 글자 키는 키 바인딩에 전달되지 않는다. |

```rust
use mir_script::prelude::*;

pub fn on_fixed_update(game: &mut Game) {
    if game.pressed("fire") && let Some([x, y]) = game.pointer_world() {
        game.set_state(0, f64::from(x));
        game.set_state(1, f64::from(y));
    }
}
```

진동은 라이브 호스트의 출력이다. 한 틱에 슬롯별 마지막 유효 요청만 소비하고, 스크립트 실행이 실패하면 해당 호출의 요청을 폐기한다. 리플레이·서버·체크포인트 복구는 장치를 구동하지 않는다. 체크포인트나 상태 해시에 진동 출력이 포함되지 않는다. 진동 임포트를 쓰는 스크립트는 `MIR_SCRIPT_RUMBLE_1`을 지원하는 플레이어가 필요하다. 실제 장치 출력은 고정 틱 바깥에서 처리하며 브라우저·OS·컨트롤러 지원 여부에 따라 무시될 수 있다.

두 손가락으로 각각 다른 물체를 잡을 때는 `touch(i)`의 ID로 접촉을 추적하고 같은 슬롯의 `touch_world(i)`로 위치를 읽는다. 중간에 빈 슬롯이 생겨도 8개 슬롯을 모두 확인한다. End·Cancel·Tap의 위치는 해당 표본을 받은 틱에만 유효하다. 같은 틱의 콜백에서 카메라를 움직여도 위치는 틱 시작 기준으로 유지된다. 녹화에는 원본 터치와 뷰포트를 저장하고 재생 시 좌표를 다시 계산한다.

`touch_world`를 쓰면 네이티브와 웹 플레이어 모두 `MIR_TOUCH_WORLD_1` 지원이 추가로 필요하다. 기존 `mir_v2.input_touch`의 20바이트 형식은 유지된다. 새 `mir_v2.input_touch_world(slot, out)`는 성공 시 `out`에 x와 y 두 개의 리틀 엔디언 f32를 쓰고 1을 반환한다. 좌표가 없으면 출력 버퍼를 건드리지 않고 0을 반환한다.

[로컬 협동 예제 Twin Orbit](../../examples/twin-orbit/README.md)은 마우스와 스틱으로 조준하고 분리된 슬롯의 상태를 처리한다. 이 API를 호출하는 스크립트를 내보낼 때는 `MIR_SCRIPT_INPUT_1`을 지원하는 플레이어가 필요하다. 기존 게임은 사용한 임포트에 따라 판정한다. 포인터·마우스·휠·패드·터치·텍스트 임포트를 쓰는 스크립트가 프로젝트에 하나도 없으면 독립 플레이어는 장치 표본을 비운 프레임을 기록한다. 바인딩한 입력원은 이미 동작 값으로 바뀌어 있으므로 결과는 같다. 방을 재시작한 틱에 누르고 있던 마우스·패드 버튼은 재시작한 방의 첫 틱에서 새로 누른 것으로 보고하지 않는다.

### 월드 질의와 게임 규칙

| 메서드 | 계약 |
| --- | --- |
| `position(entity)`, `find(center, radius, layer_mask)` | 틱 시작 시점의 XY 위치와 지정 레이어에서 가장 가까운 개체의 ID를 읽는다. 같은 거리에서는 씬과 풀의 고정 순서를 따른다. |
| `find_with_component(name, center, radius, layer_mask)` | 틱 시작에 지정 컴포넌트나 필드 없는 태그를 가진 씬 엔티티 중 반경 안의 가장 가까운 대상을 읽는다. |
| `raycast(from, to, layer_mask)` | 자기 몸체를 제외하고 처음 막힌 위치를 선분 길이의 0–1 비율로 반환한다. 물리 v1은 기존 경계 상자를 쓰고 v2는 `raycast_hit`과 같은 형상을 검사한다. |
| `raycast_hit(from, to, layer_mask)` | 물리 v2의 첫 교차 결과인 `Option<QueryHit>`를 반환한다. |
| `shape_cast(shape, from, to, layer_mask)` | 물리 v2에서 원 또는 상자의 중심을 시작점부터 끝점으로 옮길 때 처음 닿는 결과를 반환한다. 회전각은 일정하다. |
| `overlap_shape_into(shape, center, layer_mask, output)` | 물리 v2에서 슬롯 순으로 최대 32건을 기록하고 (기록 수, 잘림 여부)를 반환한다. |
| `overlap_shape(shape, center, layer_mask)` | 물리 v2에서 지정한 위치에 겹친 첫 대상을 반환한다. |
| `spawn(prototype, offset, velocity)`, `despawn(entity)` | 지정한 씬 스프라이트의 풀에서 한 슬롯을 사용하거나 반환한다. 풀에 빈 자리가 생기면 다음 생성부터 사용한다. 생성물 ID는 재사용할 때마다 바뀐다. 생성물은 선형 속도와 센서 상호작용을 사용한다. |
| `variable(id)`, `set_variable(id, value)`, `add_variable(id, delta)` | UI에서 선언한 프로젝트 변수의 틱 시작 값을 읽거나 변경을 예약한다. `add_variable`은 명령을 적용할 때 현재 값에 더한다. 값과 증감폭의 허용 범위는 ±1,000,000,000이다. |
| `read_record(address)`, `write_record(address, value)` | 테이블·행·필드 ID로 셀을 찾는다. 읽기는 틱 시작 값을 반환하며, 행이 없으면 `None`을 반환한다. 쓰기는 행이 있고 필드 타입과 일치할 때 적용된다. 타입은 `Number`, `Integer`, `Boolean`, `Reference`다. |
| `insert_record(table, row)`, `remove_record(table, row)` | 빈 슬롯에 필드 기본값으로 행을 삽입하거나, 기존 행을 제거해 슬롯을 반환한다. 같은 ID의 행이 이미 있거나 빈 슬롯이 없으면 삽입 요청은 상태를 바꾸지 않는다. |
| `enter_scene(scene)`, `emit_signal(channel)` | 다음 틱 경계의 씬 이동, 다음 틱에 수신되는 0–65,535 채널 신호를 예약한다. |
| `Event::sensor()`, `sensor_target()`, `signal()` | `SensorEntered`·`SensorExited`의 두 ID와 `Signal`의 채널을 읽는다. |
| `Event::collision_bodies()` | `CollisionStarted`·`CollisionEnded`를 일으킨 씬 강체 두 개의 ID를 UUID 순서로 반환한다. 테스트할 강체에 에디터의 **충돌 이벤트**를 켠다. |
| `Event::contact()` | 물리 v2 충돌 시작의 접촉점·법선·충격량을 `Option<ContactInfo>`로 읽는다. 종료·센서·물리 v1에서는 `None`이다. |
| `Event::pooled_entity()`, `spawn_prototype()` | 생성·제거 이벤트에서 생성물 ID를 읽는다. 생성 이벤트에는 원본 스프라이트 ID도 들어 있다. |

변경 명령은 성공한 시스템·스크립트 콜백에서만 모아 물리 계산 전에 적용한다. 스크립트 한 호출은 256개, 한 틱의 게임 명령 큐는 1,024개로 제한한다. 씬 편집기의 규칙 동작도 같은 런타임 명령을 사용한다. (게임 변수는 Project Settings에 저장되는 정의와 실행 중 값으로 구성한다.)

### 사용자 이벤트

로직 그래프의 `emit_user_event` 노드는 `payload`에 선언 기본값을 덮어쓸 값을 저장한다. 이전 편집기 초안이 저장한 `fields`도 프로젝트를 열 때 읽으며, 저장하면 `payload`를 쓴다. 한 노드에 두 키가 함께 있으면 열기 오류를 반환한다.

프로젝트의 `events`에 선언한 이벤트를 스크립트·씬 규칙·로직 그래프가 보내고 받는다. 선언 형식은 커스텀 컴포넌트와 같다. 필드 타입은 `number`, `boolean`, `string`, `vec2`, `color`, `entity`, `asset`, `enum`, `list`다. `entity`와 `asset` 필드는 `null`, 이 타입의 목록 필드는 빈 목록을 기본값으로 쓴다. 선언은 `mir.project.toml`에 저장되고, 선언이 없으면 파일과 게임 ID가 이전과 같다.

```json
{
  "events": {
    "door_bell": {
      "fields": {
        "volume": { "type": "number", "default": 1 },
        "room": { "type": "enum", "options": ["hall", "cellar"], "default": "hall" }
      }
    }
  }
}
```

```rust
use mir_script::prelude::*;

pub fn on_update(game: &mut Game) {
    // 방송: 모든 수신자가 받는다. 설정하지 않은 필드는 선언의 기본값이다.
    let queued = game.emit("door_bell").number("volume", 0.5).text("room", "cellar").send();
    // 대상 지정: 대상 엔티티와 대상 필터가 없는 수신자만 받는다.
    game.emit_to("door_bell", game.entity()).send();
    let _ = queued;
}

pub fn on_fixed_update(game: &mut Game) {
    for event in game.events() {
        if event.user("door_bell") {
            let volume = event.user_number("volume").unwrap_or(1.0);
            let _ = (volume, event.user_text("room"), event.sender());
        }
    }
}
```

| 메서드 | 계약 |
| --- | --- |
| `emit(name)`, `emit_to(name, target)` | 선언된 이벤트를 기본값으로 채워 시작한다. 선언되지 않은 이름은 콜백을 거부한다. |
| `UserEvent::number`, `boolean`, `vec2`, `color`, `entity`, `asset`, `text` | 필드를 설정한다. 없는 필드, 다른 타입, 범위를 벗어난 값(숫자 ±1e9, 색 0–1, 선택지에 없는 `enum`, 잘못된 사운드 경로, 256바이트를 넘는 텍스트)은 콜백을 거부한다. `text`는 `string`, `enum`, 사운드 `asset`에 쓰고, 사운드에 빈 문자열을 쓰면 비운다. |
| `UserEvent::send()` | 다음 틱 전달을 예약한다. 이번 틱 예산이 차면 `false`를 반환하고 이벤트를 버린다. |
| `Event::user(name)` | 이름이 같고, 방송이거나 이 콜백의 엔티티를 대상으로 한 사용자 이벤트이면 `true`다. 시스템 콜백에서는 처리 중인 엔티티가 기준이다. |
| `Event::user_number`, `user_boolean`, `user_vec2`, `user_color`, `user_entity`, `user_asset`, `user_text` | 필드 값을 읽는다. 다른 타입의 필드, 비어 있는 참조·사운드, 다른 엔티티를 대상으로 한 이벤트는 `None`이다. `user_text`는 `enum`의 선택지 이름도 돌려준다. |
| `Event::sender()`, `target()` | 보낸 엔티티와 대상 엔티티(방송이면 `None`)를 읽는다. 다른 엔티티를 대상으로 한 이벤트는 둘 다 `None`이다. |

- 전달 시점은 신호와 같다. N 틱에 보낸 이벤트는 N+1 틱의 스크립트, 씬 규칙, 로직 그래프가 한 번 받는다. 순서는 보낸 엔티티 UUID 순, 같은 엔티티 안에서는 보낸 순서다. 같은 입력이면 순서와 내용이 항상 같다.
- 한도는 한 틱에 256개와 페이로드 32 KiB, 콜백당 64개, 텍스트 값당 256바이트다. 페이로드는 필드 슬롯과 목록 항목의 고정 크기에 텍스트 바이트를 더해 계산한다. 선언은 프로젝트당 64개, 이벤트당 필드 16개다. 틱 한도를 넘은 `send`는 `false`를 반환하고 이벤트를 버리며, 씬 월드마다 처음 버릴 때 `notice` 진단을 한 번 남긴다. 씬 전환이나 퍼즐 재시작으로 새 씬 월드가 만들어지면 다시 남을 수 있다. 콜백당 한도를 넘으면 콜백을 거부한다.
- 실패한 콜백(트랩, 명령 한도 초과, 거부된 컴포넌트 변경)이 보낸 이벤트는 모두 취소된다.
- 씬이 바뀌면 마지막 틱에 보낸 이벤트(`on_stop`이 보낸 것 포함)는 다음 씬의 첫 틱에 전달된다(1.6, 아래 "씬과 세션"). 같은 씬의 재시작은 이벤트를 옮기지 않으므로 직전 틱에 보낸 이벤트는 전달되지 않는다.
- `EventKind::User`가 사용자 이벤트의 종류다. `game.events()`와 `kind()`는 다른 엔티티를 대상으로 한 사용자 이벤트도 `User`로 보여 주지만, 그 이벤트의 `user()`는 `false`이고 필드·`sender()`·`target()`은 `None`이다. `EventKind`는 `#[non_exhaustive]`이고, SDK가 모르는 종류는 `EventKind::Other`로 읽는다.
- 스크립트는 `game.events()` 또는 1.4의 `on_event` 콜백으로 받는다. 타이머·씬 규칙·로직 그래프가 보낸 이벤트의 `sender()`는 `None`이다.

목록 선언은 `{"type":"list","item":{"type":"string"},"max":4,"default":[]}`처럼 쓴다. `max`는 1–64다. 항목은 숫자, 불리언, 문자열, 열거형, 엔티티, 에셋을 지원한다.

- 씬 규칙과 로직 그래프는 `payload`에 JSON 배열을 쓴다. 타이머는 선언의 목록 기본값을 보낸다.
- 스크립트는 `game.emit("checkpoints").resize_list("labels", 2).text_at("labels", 0, "입구").text_at("labels", 1, "출구").send()`처럼 쓴다. `number_at`, `boolean_at`, `entity_at`, `asset_at`도 쓸 수 있다. 목록을 늘리면 새 항목은 타입에 따라 0, `false`, 빈 문자열, 첫 열거형 선택지 또는 `null`로 시작한다. 길이나 인덱스가 범위를 넘거나 타입이 맞지 않으면 콜백을 거부한다.
- 받는 스크립트는 `event.user_list_len("labels")`와 `event.user_text_at("labels", 0)`을 쓴다. 다른 타입은 `user_number_at`, `user_boolean_at`, `user_entity_at`, `user_asset_at`으로 읽는다. 범위를 벗어난 항목이나 타입이 맞지 않는 읽기는 `None`이다.

씬 규칙의 큐 `action`과 로직 그래프의 노드 `operation`에 같은 JSON 형식으로 이벤트를 보낼 수 있다.

```json
{"kind": "emit_user_event", "event": "door_bell", "payload": {"volume": 0.5, "room": "cellar"}}
```

`payload`에서 생략한 필드는 선언의 기본값을 쓴다. `target`을 생략하면 방송하고, 지정하면 같은 씬의 해당 엔티티를 대상으로 한다. 실행 순서는 타이머, 스크립트, 애니메이터, 그래프, 규칙 순이다. 그래프와 규칙의 발행도 같은 틱 예산을 사용한다. 그래프는 발행 후 다음 노드로 진행한다.

씬 규칙과 로직 그래프는 `{"kind": "user_event", "event": "door_bell"}` 트리거로 받는다. `"entity": <UUID>`를 더하면 그 엔티티를 대상으로 했거나 방송한 이벤트만 받는다. 이벤트 이름은 선언되어 있어야 하고, 엔티티는 같은 씬에 있어야 한다. 규칙은 이벤트가 전달된 틱에 시작하며, 같은 틱에 여러 번 전달되어도 한 번 시작한다. 규칙·그래프·타이머가 사용하는 이벤트를 지우려면 먼저 해당 참조를 제거한다.

MCP `apply_edits`에서 `{"type":"rename_event","name":"door_bell","new_name":"door_chime"}`으로 이름을 바꾼다. 공유·내장 애니메이션과 프리팹의 노출 참조, 모든 씬의 규칙과 그래프에서 발행·수신 참조를 바꾸고, 타이머와 Rust SDK 호출에서 정적으로 확인한 이름도 바꾼다. 문자열 값을 동적으로 계산하는 스크립트와 기존 컴파일 모듈은 이전 이름으로 같은 이벤트를 찾을 수 있다. 이전 이름은 다른 이벤트에 재사용할 수 없으며 디버그 출력에서는 현재 이름을 표시한다. 이 편집은 스크립트 쓰기 권한을 사용하고 한 번에 실행 취소할 수 있다.

MCP `describe_schema`의 `events` 주제가 선언, 필드 타입, 한도를 보여 준다. `debug`의 `step`은 사용자 이벤트를 `user`라는 이름으로 보고하고 `name`과 디코딩한 `payload`를 함께 싣는다. `stop_on_events: ["user"]`는 어떤 사용자 이벤트에서든 멈춘다. 세션 상태의 `dropped_user_events`는 현재 씬 월드에서 버린 이벤트 수이며, 씬이 바뀌거나 재시작하면 0부터 다시 센다. 목표·버튼 씬 링크가 틱 안에서 씬을 바꾸면 그 틱에 떠난 씬이 낸 목표·업적 이벤트(`goal_reached`, `achievement_unlocked`)는 들어간 씬 월드로 옮겨진다. `step`, 노출 트레이스, 텔레메트리는 이 이벤트를 링크 틱의 이벤트로 보고하고, 들어간 씬의 스크립트는 첫 틱에 `game.events()`로 받는다. 씬 규칙과 로직 그래프의 목표 트리거는 그 틱에 생긴 이벤트만 읽으므로 옮겨진 이벤트를 다시 받지 않는다. 떠난 씬의 규칙은 링크 틱에 이미 받았다. 충돌, 센서, 신호 같은 나머지 이벤트는 떠난 씬의 엔티티를 가리키므로 일반 씬 전환처럼 옮기지 않는다. 그 틱에 보낸 사용자 이벤트는 위 규칙대로 다음 씬의 첫 틱에 전달되고, 링크 틱의 이벤트로도 보고된다. `step`은 옮겨진 이벤트로 `stop_on_events`에서도 멈춘다. `scene_changed`는 step 도중 한 번이라도 씬이 바뀌었으면 `true`이고, 씬 그래프가 있는 프로젝트에서는 같은 씬으로 돌아가는 링크도 씬 전환으로 센다. 씬 전환 틱에 떠난 씬이 남긴 진단(그 틱의 트랩과 `on_stop` 트랩)은 들어간 씬 월드로 옮겨지므로 `step`은 그 진단이 `error`이면 멈춘다.

#### 애니메이션 노출 진입 이벤트

60 Hz 클립의 `exposures_v1`에서 각 노출에 사용자 이벤트 하나를 지정할 수 있다. 프로젝트의 `events`에 `"footstep": {"fields": {}}`처럼 필드 없이 선언한 현재 이름만 쓴다. 지정하지 않으면 `event` 키를 생략한다.

```json
{"id":"00000000-0000-4000-8000-000000000001","texture":"00000000-0000-4000-8000-000000000002","ticks":2,"pivot":[1,1],"event":"footstep"}
```

첫 실행 틱에는 첫 노출을 한 번 보내고 이전 시각을 지나 새 시각까지 진입한 노출을 차례로 보낸다. 반복 시 첫 노출도 포함한다. 반복하지 않는 클립은 마지막 노출을 유지한다. 상태 전이는 원래 클립에서 통과한 경계를 처리한 뒤 새 상태의 첫 노출을 보낸다. 스크립트가 현재 상태를 다시 지정하면 기존처럼 무시한다. 일시정지·렌더링·미리보기 중에는 발행하지 않는다.

발신자는 재생 중인 엔티티의 UUID다. 공유 클립을 사용하는 두 캐릭터나 다시 생성한 프리팹도 각자의 UUID로 방송한다. 스크립트는 다음 틱에 `sender()`로 구분한다. 기존 사용자 이벤트와 한 틱에 256건의 한도를 공유하며 초과분은 `dropped_user_events`에 포함된다.

아래는 같은 발신자가 A·B·C를 각각 1·2·1틱 동안 반복하는 예다. 1번 틱부터 재생하고 첫 네 틱의 발행만 집계했다. 쉼표는 틱 구분이고 한 칸 안의 글자는 발행 순서다.

| 배율 | 발행 틱 1, 2, 3, 4 | 건수 | 수신 틱 2, 3, 4, 5 |
|---|---|---:|---|
| 0 | –, –, –, – | 0 | –, –, –, – |
| 0.5 | A, B, –, – | 2 | A, B, –, – |
| 1 | AB, –, C, A | 4 | AB, –, C, A |
| 4 | ABCA, BCA, BCA, BCA | 13 | ABCA, BCA, BCA, BCA |

이벤트가 있는 독립 애니메이션 파일은 버전 5로 저장한다. 패키지에는 `MIR_PLAYER_EXPOSURE_EVENTS_1`을 지원하는 플레이어가 필요하다.

### 생명주기 콜백

1.4부터 스크립트는 `on_fixed_update`·`on_update` 외에 다음 콜백을 `pub fn`으로 정의할 수 있다. 정의한 함수만 호출되며, 같은 이름의 `pub`이 아닌 보조 함수는 콜백이 아니다. 편집기 빌드는 이름이 맞는 `pub fn`의 인자 개수를 검사하고, 맞지 않으면 `on_event takes (game: &mut Game, event: Event).` 같은 오류로 빌드를 멈춘다.

| 콜백 | 호출 시점 |
| --- | --- |
| `on_start(game: &mut Game)` | 씬 월드의 첫 틱에 한 번. 씬 재시작이나 재진입 뒤에도 다시 호출한다. 지속 엔티티는 씬을 옮겨도 다시 호출하지 않는다. 일시정지 중에는 일시정지 중 실행으로 표시한 스크립트만 받고, 나머지는 재개한 첫 틱에 받는다. 시스템의 `on_start`는 대상 없이 한 번 호출한다. |
| `on_stop(game: &mut Game)` | 씬 전환이나 재시작으로 씬 월드가 바뀌기 직전, 추가로 연 씬을 내릴 때 그 씬의 엔티티. 입력은 중립이고 `dt`는 0이다. 씬 전환에서는 게임 변수·게임 상태 쓰기와 사용자 이벤트만 남고(이벤트는 다음 씬의 첫 틱에 전달) 다른 명령은 버린다. 지속 엔티티는 씬을 옮길 때 호출하지 않는다. Play 중지와 게임 종료에서는 호출하지 않는다. |
| `on_event(game: &mut Game, event: Event)` | 엔티티에게 전달된 사용자 이벤트마다, 보낸 다음 틱. 판정은 `Event::user`와 같고 시스템은 모든 사용자 이벤트를 받는다. 거절된 생성(`EventKind::SpawnRejected`)은 요청한 엔티티를 담지 않으므로 기록된 다음 틱에 모든 엔티티와 시스템의 `on_event`로 전달된다. |
| `on_collision(game: &mut Game, event: Event)` | 엔티티가 참여한 접촉의 시작과 끝마다, 다음 틱. 정의하면 그 엔티티의 접촉 보고가 켜진다. 시스템은 모든 접촉을 받는다. |
| `on_sensor(game: &mut Game, event: Event)` | 엔티티가 센서이거나 센서에 드나든 몸체일 때, 다음 틱. 시스템은 모든 센서 겹침을 받는다. |

한 틱의 순서는 `on_start`, 이벤트 콜백(`on_event`, `on_collision`, `on_sensor`), 시스템 `on_update`, 엔티티 `on_fixed_update`다. 단계마다 시스템을 선언 순서로 먼저, 엔티티를 씬 순서로 나중에 호출한다. 콜백마다 연료와 명령 한도가 따로 있다.

생명주기 콜백이나 아래 호출을 쓰는 스크립트가 실패하면(트랩, 한도 초과, 호출 뒤 검증에서 거부된 명령) 그 호출의 명령과 사용자 이벤트를 버리고 `set_state` 슬롯을 호출 전 값으로 되돌린다. `static` 변수에 쓴 값은 되돌리지 않으므로 호출 도중 일부만 바뀐 채 남을 수 있다. 진단은 `on_fixed_update trapped on entity Actor (<UUID>) in scripts/actor.rs: <오류>. Its commands from this call were discarded (1 of 3 consecutive traps).` 형식이다. 연속 횟수는 콜백(업데이트 콜백, `on_start`, `on_stop`, `on_event`, `on_collision`, `on_sensor`)마다 따로 센다. 그 콜백이 실패하지 않은 틱에 성공해야 횟수가 0으로 돌아가므로, 같은 틱에 다른 대상이나 다른 이벤트에 대한 호출이 성공해도 이어진 실패는 끊기지 않는다. 한 콜백이 연속 실패 한도에 닿으면 `Script <경로> on entity … was disabled after 3 consecutive traps.`를 남기고 끈다. 호출별 실패 진단은 스크립트마다 씬 월드당 100개까지 남기고, 100번째에 `Further traps of this script are not reported.`를 덧붙인다. 비활성화 진단은 항상 남는다. 시스템 호출이 실패해도 같은 틱의 다음 대상은 계속 처리한다. 편집기가 빌드한 모듈은 Rust 섀도 스택 포인터(`__stack_pointer`)를 내보내고, 실패한 호출 뒤 MIR가 호출 전 값으로 되돌린다.

게임플레이 명령 큐는 틱마다 콜백끼리 공유한다. 남은 자리를 넘기면 해당 콜백 전체가 실패하고 이전 콜백이 넣은 명령은 유지된다. 이 실패는 큐에 넣으려던 콜백에 귀속되며, 같은 콜백이 연속 실패 한도에 닿으면 스크립트가 비활성화된다.

런타임 진단의 `severity`는 `notice` 또는 `error`다. 이벤트·부모 변경·타이머·트윈 등 저장 한도에 따른 알림은 출력하고 틱을 계속 진행한다. 스크립트 트랩과 거부된 콜백은 오류로 보고한다. CLI 실행·리플레이, 플레이어 스모크·노출 트레이스, 서버 리플레이와 MCP `run`·`debug step`은 오류에서 멈춘다. 플레이 중인 네이티브 플레이어와 실시간 서버는 오류를 보고하면서 콜백 복구 규칙에 따라 계속 실행한다. MCP 디버그 세션의 `dropped_gameplay_events`는 현재 씬 월드에서 틱 예산을 넘겨 버린 게임플레이 이벤트 수다. 씬 월드마다 처음 버릴 때 알림을 한 번 남긴다.

### 변환·다른 엔티티·시간·표현

`mir_v2` 호출은 대상 엔티티를 인자로 받는다. 현재 콜백의 엔티티에는 `game.entity()`를 넘긴다. 읽기는 이번 틱 앞선 콜백의 변경까지 포함한 현재 값이고, 씬에 없는 엔티티면 `None`이다. 설정은 콜백이 성공한 뒤 순서대로 적용하며, 씬에 없는 엔티티나 범위를 벗어난 값은 콜백을 거부한다.

| 메서드 | 계약 |
| --- | --- |
| `position_of`, `rotation_of`, `rotation_quat_of`, `scale_of` | 로컬 위치, Z축 회전(라디안, -π~π), 회전 쿼터니언, 배율을 읽는다. |
| `set_position`, `set_rotation`, `set_rotation_quat`, `set_scale` | 위치는 축마다 ±1,000,000, 배율은 0 초과 10,000 이하다. 쿼터니언은 정규화해 저장하고, 2D 프로젝트에서는 Z축 회전만 받는다. v2의 기본 박스 충돌체는 부모를 포함한 월드 배율 변경을 반영하며, 명시적 충돌 형상의 치수는 월드 단위로 유지한다. |
| `teleport_kinematic(entity, position)` | 물리 v2의 활성 키네마틱 몸체를 로컬 위치에 순간이동시킨다. 경로를 따라 다른 몸체를 밀거나 센서·목표를 통과하지 않는다. 도착점의 실제 접촉은 판정하고, 설정된 선속도·각속도는 도착 위치에서 적용한다. 잘못된 대상은 콜백 전체를 거부한다. 물리 단계 전에 위치 명령을 여러 번 실행하면 마지막 명령의 이동 방식을 적용한다. 일시정지 중에는 재개 시 적용한다. `set_position`의 키네마틱 이동 경로는 그대로 유지한다. 이 임포트를 쓰는 게임은 `MIR_PHYSICS_TELEPORT_1`을 지원하는 플레이어가 필요하다. |
| `set_visible` | 스프라이트와 UI를 숨기거나 다시 보인다. 몸체는 그대로다. |
| `query(component)` → `Query` | 사용자 컴포넌트를 가진 엔티티를 씬 순서로 나열한다. 기준은 콜백 시작 때 확정된 상태다. `len`, `get`, `for` 순회를 쓴다. 새 `query`를 시작하면 이전 `Query`는 더 엔티티를 내지 않으므로, 안쪽 질의 전에 바깥 결과를 모아 둔다. |
| `has_field`, `field_number`, `field_boolean`, `field_vec2`, `field_color`, 대응하는 `set_field_*` | 다른 엔티티의 사용자 컴포넌트 필드. 읽기는 콜백 시작 때 확정된 값이다. 쓰기는 선언된 필드와 타입이 맞아야 하며, 대상이 그 컴포넌트를 갖지 않으면 호출 뒤 검증에서 콜백 전체를 거부한다. |
| `field_text`, `field_entity`, `field_asset`, 대응하는 `set_field_*` | 문자열·열거형·사운드 경로, 엔티티 ID, 텍스처 ID를 읽고 쓴다. 엔티티와 텍스처는 `None`으로, 사운드는 빈 문자열로 참조를 비운다. |
| `field_len`, `set_field_len`, `field_number_at`, `field_boolean_at`, `field_text_at`, `field_entity_at`, `field_asset_at`, 대응하는 `set_field_*_at` | 리스트의 길이와 항목을 읽고 쓴다. 같은 콜백에서 리스트를 늘린 뒤 새 항목에 쓸 수 있다. 읽기는 콜백 시작 때 확정된 값이며, 선언한 최대 길이나 실제 인덱스를 넘긴 쓰기는 콜백 전체를 거부한다. |
| `tick`, `scene_time` | 세션의 고정 틱 번호(첫 틱 1)와 씬 월드 시작 뒤 게임 시간(초). 게임 시간은 시간 배율을 따라 느려지고 멈춘다. |
| `random_u32`, `random_f32`, `random_range(low, high)` | 인스턴스마다 씬 UUID와 엔티티(시스템은 이름)로 시드한 PCG32 스트림. 같은 입력은 같은 값을 낸다. 같은 씬을 다시 시작하면 처음부터 나오고, 씬 전환으로 다시 들어오면 방문 횟수를 섞어 다른 값이 나온다. 지속 엔티티는 스트림을 이어서 쓴다. `random_range`는 치우침이 없다. |
| `set_animation_state`, `animation_state_is` | 애니메이터 상태를 이름으로 바꾸거나 확인한다. 없는 상태는 `false`, 현재 상태로의 전환은 아무것도 하지 않는다. |
| `set_tint`, `tint` | 스프라이트 색을 바꾸거나 읽는다. 스프라이트가 없으면 `set_tint`는 콜백을 거부하고 `tint`는 `None`이다. |
| `set_ui_text`, `clear_ui_text` | UI 문구를 최대 256바이트로 바꾸거나 저작한(번역된) 문구로 되돌린다. UI가 없거나 이번 호출에서 4 KiB를 넘기면 `set_ui_text`가 `false`다. |
| `camera_set_effects(camera, exposure_ev, gain_rgb, blur_radius)` | 카메라별 월드 후처리. 노출 −16–16 EV, RGB 게인 0–16, 블러 반경 0–32 렌더 픽셀. 기본값 (0, [1; 3], 0)은 효과를 끈다. 선형 색 공간에서 RGB를 증폭하며 HUD는 제외한다. LDR에서는 1을 넘는 값이 잘린다. 잘못된 인자는 콜백을 거부한다. |
| `camera_follow`, `camera_zoom` | 플레이 카메라가 엔티티를 따라가게 하고, 따라가는 카메라의 줌을 0.2–500으로 정한다. 따라가는 카메라가 없으면 줌은 효과가 없다. |
| `play_sound(entity, gain)` | 엔티티의 사운드 클립을 0–4 배율로 한 번 재생한다. 클립이 없거나 이번 틱 스크립트 재생이 64개에 닿으면 `false`다. |

색, 숨김, UI 문구 재정의는 씬 월드가 바뀔 때까지 유지된다. 재정의한 엔티티만 스냅숏과 상태 해시에 반영되므로 이 호출을 쓰지 않는 프로젝트의 `game_id`와 리플레이 해시는 그대로다.

컴포넌트 문자열은 값당 최대 4096 UTF-8 바이트이며, 다른 엔티티에 쓰는 문자열은 콜백당 합계 16 KiB까지 허용한다. 시스템의 현재 엔티티에 직접 쓴 값이 먼저 반영되고, 대상 엔티티를 지정한 쓰기는 이후에 호출 순서대로 적용된다. 텍스처 필드를 쓰는 스크립트가 있으면 런타임에서 선택할 수 있도록 프로젝트 텍스처를 패키지에 포함한다.

### 물리 v2의 형상 질의와 접촉 읽기

범위 공격은 같은 적의 충돌체 여러 개가 겹쳐도 첫 접점만 받는다. 타일은 마지막 한 건으로 합치며 `entity`가 `None`이다. 빈 버퍼도 겹친 대상이 있으면 잘림을 보고한다. 네이티브 내보내기에는 `MIR_MULTI_OVERLAP_1`이 필요하다.

```rust
let mut hits = [QueryHit::default(); MAX_OVERLAPS];
let (count, truncated) = game.overlap_shape_into(
    QueryShape::Circle { radius: 2.0 }, center, enemy_mask, &mut hits,
);
for hit in &hits[..count] {
    if let Some(enemy) = hit.entity {
        game.apply_impulse(enemy, [1.0, 0.0]);
    }
}
// truncated가 참이면 기록하지 못한 대상이 있다.
```

`raycast_hit`·`shape_cast`·`overlap_shape`·`overlap_shape_into`는 틱 시작 시점의 월드 좌표를 사용한다. 자기 몸체, 센서와 열린 문은 제외한다. 레이어 번호가 `n`이면 마스크의 `1 << n` 비트로 선택한다. 타일은 레이어 0이다. 좌표의 각 성분은 ±1,000,000 이내의 유한값이며 반지름과 반쪽 크기는 0.0001부터 100,000까지다. 형상은 `QueryShape::Circle { radius }` 또는 `QueryShape::Box { half_extents, angle }`로 지정한다. 상자의 각도는 반시계 방향의 도 단위다.

세 메서드는 빗나갔거나 입력 범위를 벗어났거나 물리 v1일 때 `None`을 반환한다. `Some(hit)`의 `entity`는 엔티티에 닿으면 `Some(EntityId)`, 타일에 닿으면 `None`이다. `point`는 대상 위의 월드 좌표이고 `normal`은 대상 바깥을 향한다. `fraction`은 전체 이동 거리에서 처음 닿기까지의 비율이며 시작 시 겹쳐 있으면 0이다. 레이를 몸체 내부에서 시작하면 시작점과 영벡터 법선을 반환한다. 같은 거리에서는 먼저 배치한 엔티티와 먼저 등록한 형상이 우선한다.

다음 예제는 반지름 0.25인 물체가 오른쪽으로 최대 두 단위 이동할 수 있을 때 처음 막히는 지점까지의 거리를 상태 슬롯 0에 저장한다. 충돌 콜백은 접촉 법선을 따라 가해진 충격량의 크기를 슬롯 1에 남긴다.

```rust
use mir_script::prelude::*;

pub fn on_fixed_update(game: &mut Game) {
    let Some([x, y]) = game.position(game.entity()) else { return };
    let disk = QueryShape::Circle { radius: 0.25 };
    let hit = game.shape_cast(disk, [x, y], [x + 2.0, y], u32::MAX);
    game.set_state(0, 2.0 * f64::from(hit.map_or(1.0, |h| h.fraction)));
}

pub fn on_collision(game: &mut Game, event: Event) {
    if let Some(contact) = event.contact() {
        game.set_state(1, f64::from(contact.impulse));
    }
}
```

`ContactInfo.point`는 월드 접촉점이다. `normal`은 `event.collision_bodies()`가 반환한 첫 번째 몸체에서 두 번째 몸체를 향한다. 콜백을 받는 쪽이 바뀌어도 방향은 유지된다. 캐릭터 이동 등 솔버가 충격량을 계산하지 않는 접촉은 `Some`이며 `impulse`는 0이다. 접촉 정보가 없는 `None`과 구분한다. 새 질의나 접촉 읽기를 사용하는 스크립트는 네이티브 내보내기에서 `MIR_PHYSICS_QUERIES_1`을 지원하는 플레이어를 요구한다.

### 동적 몸체에 힘과 충격량 적용

프로젝트의 물리 버전이 `v2`일 때 플레이어 컨트롤러가 없는 활성 동적 몸체에 사용한다. 벡터는 월드 좌표계의 X, Y 순서이고 질량 중심에 적용한다. 각 성분은 유한하고 절댓값이 1,000,000 이하여야 한다. 대상이나 값이 잘못되면 그 콜백에서 예약한 힘과 충격량을 포함해 모든 명령이 취소된다.

| 메서드 | 적용 방식 |
| --- | --- |
| `apply_force(entity, [fx, fy])` | 물리 한 스텝 동안 힘을 가한다. 속도 변화량은 힘에 스텝 시간을 곱하고 질량으로 나눈 값이다. 지속하려면 매 틱 호출한다. |
| `apply_impulse(entity, [jx, jy])` | 충격량을 한 번 가한다. 속도 변화량은 충격량을 질량으로 나눈 값이다. 스텝 시간을 곱하지 않는다. |

성공한 콜백의 명령은 다음 물리 스텝에 반영된다. 일시정지나 시간 배율 0으로 물리가 멈춘 동안에도 실행되는 스크립트가 있으면 그동안의 명령이 누적된다. 힘과 충격량은 따로 더하고 적용 시점에 각 합계의 축별 값을 ±1,000,000으로 제한한다.

다음 스크립트는 시작할 때 물체를 위로 한 번 밀고, 이후 좌우 입력에 따라 가속한다.

```rust
use mir_script::prelude::*;

pub fn on_start(game: &mut Game) {
    game.apply_impulse(game.entity(), [0.0, 3.0]);
}

pub fn on_fixed_update(game: &mut Game) {
    if !game.paused() && game.dt() > 0.0 && game.move_x() != 0.0 {
        game.apply_force(game.entity(), [12.0 * game.move_x(), 0.0]);
    }
}
```

네이티브 내보내기에서는 컴파일한 모듈이 `mir_v2.apply_force` 또는 `mir_v2.apply_impulse`를 가져오면 몸체 설정이 기본값이어도 `MIR_PHYSICS_DYNAMICS_1`을 지원하는 플레이어가 필요하다.

### 프리팹 생성

1.3부터 `max_instances`가 1 이상인 프리팹을 실행 중에 생성할 수 있다. 노드에 스프라이트, 이동 몸체, 사용자 컴포넌트, 애니메이션, 재설정 가능한 엔티티 스크립트와 사운드를 붙일 수 있다. 정적 몸체는 물리 `v2`에서만 허용한다. 플레이어·카메라·UI처럼 씬 전체에 영향을 주는 동작은 검증에서 거부한다. 월드는 로드 때 프리팹마다 `max_instances`개의 인스턴스 자리를 예약한다.

네이티브 Play와 플레이어는 프리팹 노드가 실제로 생성될 때 자동 재생을 시작한다. 예약만 했다가 취소한 인스턴스는 소리를 내지 않는다. 반복 재생은 인스턴스가 삭제되면 멈춘다. `play_sound`에 생성된 엔티티 ID를 넘기면 해당 인스턴스의 클립을 한 번 재생한다. 같은 자리를 재사용해도 새 ID를 사용해야 한다.

| 메서드 | 계약 |
| --- | --- |
| `prefab(name)` → `Option<PrefabId>` | 생성 가능한 프리팹을 이름으로 찾는다. 배치 전용 프리팹이나 없는 이름은 `None`이다. |
| `spawn_prefab(prefab).at(x, y).rotation(r).velocity(vx, vy).send()` → `Option<EntityId>` | 다음 틱 시작에 인스턴스를 만든다. 위치와 회전은 절대값이고 기본은 원점과 0이다. `velocity`를 부르지 않으면 루트 몸체는 프리팹의 초기 속도로 시작하고, `velocity(0, 0)`은 정지 상태로 시작한다. 성공하면 루트 엔티티 ID를 바로 돌려준다. 빈 자리가 없거나, 프리팹의 최대 생성 수가 0이거나, 그 ID의 프리팹이 없으면 `None`이고 같은 틱에 `SpawnRejected` 이벤트가 기록되어 다음 틱의 `on_event`로 전달된다. 예약은 콜백의 명령 한도에 포함되며, 한도를 넘는 `send()`는 다른 명령처럼 콜백을 실패시킨다(트랩). 콜백이 실패하면 그 호출의 예약이 모두 취소된다. |
| `despawn_spawned(entity)` | 생성한 인스턴스의 루트를 다음 틱 시작에 지운다. 프리팹 생성으로 만든 엔티티가 아니면 `false`를 돌려준다. 아직 들어오지 않은 예약을 지우면 `Spawned`와 `Despawned` 이벤트가 모두 나지 않는다. 자식 인스턴스도 지우고, 붙어 있던 작성된 엔티티는 씬 루트로 남긴다. 지운 자리는 같은 프리팹의 다음 생성에 쓰이며 그때 ID가 바뀐다. |
| `set_parent(entity, parent)`, `parent_of(entity)` | 다음 틱 시작에 부모를 바꾸거나(`None`은 루트) 현재 부모를 읽는다. 로컬 변환은 그대로다. 몸체를 가진 엔티티, 순환, 생성 인스턴스의 루트가 아닌 노드는 거부한다. 한 틱의 부모 변경 요청은 1024개까지 받고, 넘친 요청은 버리며 씬 월드마다 처음 한 번 진단을 남긴다. 씬을 다시 시작하거나 다시 들어가면 작성된 엔티티는 작성된 부모로 돌아간다. |
| `Event::rejected_prefab()`, `spawn_rejection()` | `EventKind::SpawnRejected` 이벤트의 프리팹 ID와 이유(`Capacity`, `UnknownPrefab`, `NotSpawnable`)를 읽는다. |

생성 ID는 세션 순번으로 정해지므로 같은 입력은 같은 ID를 낸다. 생성 이벤트(`Spawned`)는 `spawn_prototype()`에 프리팹 ID를 담는다. 규칙과 로직 그래프는 같은 계약의 `spawn_prefab`(앵커 엔티티 기준 오프셋 또는 절대 위치), `set_parent` 명령을 쓴다. 규칙·그래프의 앵커는 검증에서 그 씬의 작성된 엔티티로 제한되므로 실행 중에 항상 찾을 수 있다. 규칙·그래프의 `velocity`가 `(0, 0)`이면 프리팹의 초기 속도를 쓴다. 기존 `spawn(prototype, …)`의 스프라이트 풀은 그대로다.

### 시간 배율·타이머·트윈

예약된 씬 전환을 적용하는 고정 틱은 월드를 교체한 뒤 종료된다. 이 틱에는 실제 시계와 게임 시계가 모두 그대로이며, 이어받은 실제 시간 타이머와 시간 배율 트윈은 다음 시뮬레이션 틱부터 진행한다.

고정 틱은 늘 초당 60번이다. 시간 배율(0–4, 천분의 1 단위로 반올림, 기본 1)은 틱마다 흐르는 게임 시간에 곱해진다. 몸체, 길찾기, 애니메이션, `game.dt()`, `scene_time`, 게임 시계의 타이머·트윈·규칙·그래프 대기가 게임 시간을 따른다. 배율 변경은 다음 틱 시작에 적용된다. 배율 0은 일시정지다. 일시정지 중에도 스크립트는 `dt()`가 0인 채로 돌고, 규칙·그래프의 트리거와 0틱 큐가 실행되므로 버튼 규칙으로 다시 시작할 수 있다. 실제 시계(`real`)를 고른 타이머·트윈·규칙·그래프는 배율과 상관없이 틱마다 흐른다.

| 메서드 | 계약 |
| --- | --- |
| `time_scale()`, `set_time_scale(scale)` | 현재 배율을 읽고 다음 틱부터의 배율을 정한다. 0–4 밖이거나 유한하지 않은 값은 `false`를 돌려주고 아무것도 바꾸지 않는다. 실행 중인 시간 배율 트윈은 멈춘다(규칙·그래프의 `set_time_scale`도 같다). |
| `start_timer(name)`, `start_timer_for(name, target)`, `start_timer_on(name, target, ticks)` | 프로젝트에 선언한 타이머를 시작(실행 중이면 다시 시작)한다. 끝나면 선언한 사용자 이벤트를 보내고, 이벤트는 다음 틱에 스크립트·규칙·그래프에 전달된다. `target`이 있으면 그 엔티티와 대상 필터가 없는 수신자만 받는다(`EntityId(0)`은 전체). `ticks`가 0보다 크면 선언한 길이 대신 쓴다. 반복 타이머는 끝날 때마다 같은 길이로 다시 시작한다. 한 틱에 여러 타이머가 끝나면 처음 시작한 순서(다시 시작해도 자리는 그대로)로, 한 타이머가 여러 번 끝나면 그 횟수를 이어서 보낸다. 실행 중인 타이머 수와 이 콜백에서 이미 시작한 다른 타이머 수의 합이 프로젝트의 `settings.time.timers`에 닿으면 `false`이고(같은 타이머를 다시 시작하는 것은 자리를 더 쓰지 않는다) 씬 월드마다 처음 한 번 진단을 남긴다. 선언하지 않은 이름은 콜백을 거부한다. |
| `cancel_timer(name, target)`, `timer_remaining(name, target)` | 타이머를 취소하고 실행 중이었는지 돌려준다. 남은 틱(그 타이머 시계 기준, 올림)을 읽고 실행 중이 아니면 `None`이다. |
| `tween(entity, property, to, ticks)` → `Tween` | `.from(values)`, `.easing(Easing::…)`, `.real_time()`을 붙이고 `.start()`로 시작한다. 시작 값을 주지 않으면 이번 틱 트윈 단계에서 속성의 현재 값을 잡는다. 같은 대상의 트윈을 교체하고, 마지막 틱에 끝 값을 정확히 쓴다. 앞서 예약한 시작과 정지까지 반영해 새 대상이 `settings.time.tweens` 한도를 넘으면 `false`이고 씬 월드마다 처음 한 번 진단을 남긴다. `true`는 시작이 예약되었다는 뜻이다. 같은 틱에 규칙·그래프의 트윈이 트윈 단계보다 먼저 마지막 자리를 차지하면 그때 거부되고 같은 진단이 남는다. 몸체를 가진 엔티티의 변환, 스프라이트 없는 색, 조명 없는 조명 불투명도, 엔티티에 없는 컴포넌트, 숫자·`vec2`·색이 아닌 필드, 범위를 벗어난 값은 콜백을 거부한다. |
| `stop_tween(entity, property)` | 해당 트윈을 현재 값에서 정지하도록 예약한다. 반환값은 콜백 시작 때 실행 중이었는지를 나타낸다. 이번 틱에 새로 예약한 시작을 취소하면서도 `false`를 돌려줄 수 있다. |

트윈 단계에서 스크립트 요청을 호출 순서로 적용한다. 한도가 1이어도 A를 교체한 뒤 정지하면 A가 멈춘다. A를 정지한 뒤에는 같은 틱에 B를 시작할 수 있다. 한 콜백의 시작·정지 호출은 합계 64번까지이고, 씬 월드의 트윈 단계 사이에 보관하는 요청은 최대 1,024건이다. 어느 쪽이든 초과하면 해당 콜백을 오류로 처리하고 그 콜백의 요청을 전부 취소한다. 이전에 성공한 콜백의 요청은 유지한다.

타이머를 삭제하거나 이름을 바꿀 때 기존 이름을 쓰는 Rust SDK 호출을 확인한다. 문자열 리터럴, 문자열 상수, 리터럴로 초기화한 불변 변수에서 확인된 참조는 파일과 줄 번호를 알려준다. 한 편집에 스크립트와 타이머를 같이 변경할 수 있다. 런타임에 계산한 이름은 타이머 API가 호출될 때 검증한다.

`TweenProperty`는 `Position`, `Rotation`, `Scale`, `Color`, `LightOpacity`, `Field { component, field }`, `TimeScale`이다. 값의 개수는 2D 위치·배율 2개(3D는 3개), 2D 회전 1개(Z축 라디안, 3D는 쿼터니언 4개), 색 4개(RGBA 0–1), 조명 불투명도·숫자 필드·시간 배율 1개, `vec2` 필드 2개다. `TimeScale` 트윈은 늘 실제 시계로 흐르고 엔티티를 무시한다. `Easing`은 `Linear`, `Hold`, `SmoothStep`, `SmootherStep`, `QuadIn`·`QuadOut`·`QuadInOut`, `CubicIn`·`CubicOut`·`CubicInOut`, `QuartIn`·`QuartOut`·`QuartInOut`, `BackIn`, `BackOut`이고 이 순서가 ABI다. 진행도는 정수 시계에서 닫힌 형식으로 계산하므로 같은 입력은 네이티브와 웹에서 같은 값을 낸다.

규칙의 큐 `{"kind": "tween", "tween": {...}}`와 로직 그래프의 같은 모양 노드가 같은 트윈을 시작한다. 게임 명령 `set_time_scale`, `start_timer`, `cancel_timer`를 규칙과 그래프에서 쓸 수 있다. 규칙과 그래프의 `clock`(기본 `game`)이 큐 틱과 `wait`가 어느 시계로 흐를지 정한다. 타이머는 `mir.project.toml`의 `[[timers]]`(`id`, `name`, `ticks`, `repeat`, `clock`, `event`)로 선언하며 편집 연산은 `define_timer`·`delete_timer`다. 시간 기능을 쓰지 않는 프로젝트의 파일, `game_id`, 리플레이 해시는 그대로다.

```rust
use mir_script::prelude::*;

pub fn on_start(game: &mut Game) {
    game.set_time_scale(0.5);
    game.start_timer("bell");
}

pub fn on_event(game: &mut Game, event: Event) {
    if event.user("ding") {
        let me = game.entity();
        let _ = game
            .tween(me, TweenProperty::Color, &[1.0, 0.0, 0.0, 1.0], 30)
            .easing(Easing::QuadOut)
            .start();
    }
}
```

### 씬과 세션

1.6부터 실행은 세션과 씬 월드로 나뉜다. 씬 전환(`enter_scene`, 규칙·그래프의 `enter_scene`)은 씬 월드를 바꾸고 세션은 그대로 둔다. 세션에 남는 것은 게임 변수, 게임 상태, 시간 배율과 두 시계, 대상이 없거나 지속 엔티티에게 시작한 타이머, 실행 중인 시간 배율 트윈과 지속 엔티티의 사용자 컴포넌트 필드 트윈, 마지막 틱의 사용자 이벤트(`on_stop`이 보낸 것 포함), 일시정지, 지속 엔티티다. 필드 트윈은 다음 씬에 들어온 엔티티에서 원래 진행 시간으로 이어진다. 나머지 타이머와 트윈은 버린다. 업적은 1.6 이전처럼 씬 월드마다 따로 쌓인다. 같은 씬의 재시작은 시간과 사용자 이벤트를 옮기지 않는다. 그 씬이 작성한 지속 엔티티는 방과 함께 처음부터 시작하고, 다른 씬에서 들어온 지속 엔티티는 값을 그대로 가지고 남는다.

네이티브 플레이어는 시작할 때 모든 씬 월드를 만들어 두고, 씬에 다시 들어가거나 재시작할 때 그 월드를 처음 상태로 되돌려 다시 쓴다. 스크립트가 보는 상태(메모리, `static`, `set_state` 슬롯, 난수, `on_start`)는 새로 만든 월드와 같다. 직접 만든 Wasm 모듈이 내보내지 않은 가변 전역을 쓰거나, 표를 바꾸거나, 데이터 세그먼트를 버리거나, 메모리를 늘리면 그 씬은 들어갈 때마다 새로 만들어지며 전환이 메모리를 할당한다. MIR SDK로 빌드한 스크립트는 할당자가 없어 이런 일을 하지 않는다.

엔티티의 `gameplay.persist`를 씬 루트에 켜면 그 하위 트리가 지속 엔티티가 된다. 씬을 옮길 때 변환, 속도, 사용자 컴포넌트 값, 숨김·색 재정의, 스크립트의 메모리·내보낸 전역·`set_state` 슬롯·난수 스트림을 그대로 가지고 다음 씬에 들어가며 `on_stop`과 `on_start`를 다시 부르지 않는다. 다른 씬에 같은 ID의 같은 하위 트리를 지속으로 두면 그 씬에서 시작할 수 있고, 들어온 지속 엔티티가 그 자리를 차지한다. 지속 노드는 생성 가능한 프리팹 노드가 가질 수 있는 것만 가질 수 있고, 프롭을 Rapier로 시뮬레이션하는 씬이 있으면 동적 몸체를 가질 수 없다. 지속 엔티티의 스크립트는 생성 인스턴스처럼 초기화 가능해야 한다(내보내지 않은 가변 전역 금지).

씬 그래프의 `additive`는 기본 씬마다 위에 추가로 열 수 있는 씬을 8개까지 선언한다. 추가로 연 씬의 엔티티는 작성된 ID 그대로 기본 씬 월드에 들어오므로 스크립트가 그 ID로 다룰 수 있다. 규칙과 그래프의 엔티티 참조(트리거 대상, 타이머 대상, 프리팹 기준점 등)는 지금은 기본 씬이 작성한 엔티티만 검증을 통과한다. 추가 씬은 지속 엔티티, 규칙, 로직 그래프, 타일, 나가는 링크를 가질 수 없고, ID는 기본 씬·다른 추가 씬·모든 지속 엔티티와 달라야 한다. 각 월드는 선언된 추가 씬과, 그 씬이 직접 두지 않은 모든 지속 하위 트리의 행을 미리 예약하고, 그 합계가 `max_entities` 안에 있어야 한다. 열고 내리는 일은 다음 틱 경계에 일어나므로 시뮬레이션 틱에 할당을 하지 않는다.

| 메서드 | 계약 |
| --- | --- |
| `load_scene(scene)` → `Option<SceneHandle>` | 다음 틱 경계에 씬을 추가로 열고, 그 틱에 엔티티의 `on_start`를 부른다. 이미 열려 있거나 여는 중이면 같은 핸들을 돌려준다. 지금 기본 씬에 선언되지 않은 씬은 `None`이고 씬 월드마다 처음 한 번 진단을 남긴다. 씬 전환을 기다리는 중이어도 `None`이다. |
| `unload_scene(handle)` | 다음 틱 경계에 씬을 내린다. 엔티티는 `on_stop`을 받고 빠진다. 아직 들어오지 않은 열기는 취소된다. 내리면 핸들이 만료되어 다시 내려도 `false`다. |
| `scene_handle(scene)` | 추가로 열려 있거나 여는 중인 씬의 핸들. |
| `paused()`, `set_paused(on)` | 게임 일시정지를 읽고 다음 틱부터 바꾼다. 일시정지 중 게임 시간은 배율 0처럼 서지만 배율은 남아 재개하면 다시 적용된다. 물리·접촉·길찾기·애니메이터·리스너가 멈추고, 실제 시계 타이머·트윈·규칙·그래프는 흐른다. 스크립트는 엔티티의 `gameplay.while_paused`나 시스템의 `while_paused`를 켠 것만 실제 틱 간격을 `dt()`로 받아 실행된다. 일시정지는 씬 전환 뒤에도 남는다. 편집기의 일시정지와 플레이어 설정 화면은 별개로 틱을 멈춘다. |
| `is_persistent(entity)` | 엔티티(`EntityId(0)`은 자신)가 지속 하위 트리에 속하는지. |

규칙과 그래프는 `{"kind": "enter_scene", "scene": …, "mode": "additive"}`, `{"kind": "unload_scene", "scene": …}`, `{"kind": "set_paused", "paused": true}`를 쓴다. 규칙·그래프는 자기 기본 씬에 선언된 추가 씬만 열고 내릴 수 있고, 검증이 나머지를 거부한다. 이 기능을 쓰지 않는 프로젝트의 파일, `game_id`, 리플레이 해시는 그대로다.

```rust
use mir_script::prelude::*;

const MAP: EntityId = EntityId(0x0e);

pub fn on_fixed_update(game: &mut Game) {
    if game.action("map") {
        match game.scene_handle(MAP) {
            Some(handle) => {
                game.unload_scene(handle);
            }
            None => {
                game.load_scene(MAP);
            }
        }
    }
    // 누르고 있는 동안이 아니라 누른 순간에만 바꾼다. 일시정지 중에도 다시 풀려면
    // 이 스크립트의 엔티티에 `gameplay.while_paused`를 켜야 한다.
    let held = game.action("pause");
    if held && game.state(0) == 0.0 {
        let paused = game.paused();
        game.set_paused(!paused);
    }
    game.set_state(0, if held { 1.0 } else { 0.0 });
}
```

### 스크립트 한도

프로젝트 설정의 `script_limits`가 콜백 하나의 예산을 정한다. 기본값과 같으면 `mir.project.toml`에 쓰지 않는다. GPUI 프로젝트 설정의 **고급 설정 → 스크립트 한도**, MCP `apply_edits`의 `update_settings`에서 바꿀 수 있고 둘 다 한 번의 Undo로 되돌린다.

| 필드 | 기본값(최솟값) | 엔진 상한 |
| --- | --- | --- |
| `fuel_per_callback` | 200,000 | 5,000,000 |
| `memory_bytes` | 2 MiB, 64 KiB 단위 | 16 MiB |
| `commands_per_callback` | 256 | 1,024 |
| `consecutive_traps` | 3(최솟값 1) | 100 |

범위를 벗어나면 `script_limits.fuel_per_callback must be between 200000 and 5000000 (got 100)` 같은 오류로 거부한다. 원래 API만 쓰는 스크립트에도 연료·메모리·명령 한도는 적용되고, 연속 실패 한도만 적용되지 않는다.

## 이전 프로젝트 옮기기

0.6.4부터 실행 스크립트는 `scripts/*.rs`를 사용한다. 이전 버전의 `.rhai`가 등록된 프로젝트는 사본에서 콜백을 Rust로 옮긴 후 열 수 있다. 엔티티는 `on_fixed_update`, 시스템은 `on_update`로 만들고, 프로젝트 매니페스트의 스크립트 목록과 시스템 경로, 각 씬 엔티티의 스크립트 경로를 새 파일에 맞춘다. 원본 파일은 사용자가 직접 보관한다.

## 커스텀 컴포넌트

프로젝트의 `components`가 스키마 레지스트리입니다. 정의의 `fields`에 필드
이름, `type`, `default`를 지정합니다. 엔티티의 `components`에는 부착한
컴포넌트의 실제 값을 저장합니다. 스키마 등록만으로 엔티티에 자동 부착되지는 않습니다.

프로젝트 스키마 예시:

```json
{
  "components": {
    "Speed": {
      "fields": {
        "value": { "type": "number", "default": 4.0 },
        "active": { "type": "boolean", "default": true },
        "label": { "type": "string", "default": "플레이어 이동" }
      }
    }
  }
}
```

해당 컴포넌트를 부착한 엔티티의 데이터 부분:

```json
{
  "components": {
    "Speed": { "value": 4.0, "active": true, "label": "플레이어 이동" }
  }
}
```

- 컴포넌트·필드·시스템 이름은 ASCII 영문자로 시작하며 영문자·숫자·밑줄만
  사용합니다. 최대 64자이며 대소문자를 구분합니다.
- `number`는 절댓값 `1,000,000,000` 이하의 유한한 수, `boolean`은 불리언,
  `string`은 UTF-8 기준 최대 4096바이트의 문자열입니다. 기본값도 같은 검증을 받습니다.
- 구조 타입은 다음과 같습니다. `entity`와 `asset`의 기본값은 항상 `null`이고 파일에서
  생략합니다. 엔티티·에셋 목록의 기본값은 빈 배열입니다. 다른 목록은 기본값을 생략하면 빈 배열입니다.

  | 스키마 | 값 |
  |---|---|
  | `{"type":"vec2","default":[0,0]}` | 절댓값 1e9 이하의 유한한 수 2개 |
  | `{"type":"color","default":[1,1,1,1]}` | 0–1 범위의 수 4개(RGBA) |
  | `{"type":"entity"}` | 같은 씬 엔티티의 소문자 UUID 문자열 또는 `null` |
  | `{"type":"asset","asset":"texture"}` | 프로젝트 `textures`의 UUID 또는 `null` |
  | `{"type":"asset","asset":"sound"}` | 사운드 파일 경로 또는 `null` |
  | `{"type":"enum","options":["idle","chase"],"default":"idle"}` | 선택지 문자열 하나. 선택지는 1–64개, 각 1–64바이트이며 중복 불가 |
  | `{"type":"list","item":{"type":"number"},"max":8,"default":[]}` | 길이가 `max`(1–64) 이하인 배열. 항목은 `number`, `boolean`, `string`, `enum`, `entity`, `asset` |

  엔티티 목록과 에셋 목록의 항목은 `null`일 수 있지만 기본값에는 `null` 항목을 넣을 수
  없습니다. 엔티티를 삭제하면 그 엔티티를 가리키던 필드와 목록 항목이 `null`이 됩니다.
  합성을 배치하면 합성 안을 가리키는 `entity` 필드는 새 UUID로 바뀌고 밖을 가리키는 필드는
  `null`이 됩니다. 패키지는 `asset` 필드가 가리키는 텍스처와 사운드를 포함하고, 사운드
  파일을 옮기면 경로도 함께 바뀝니다. 애니메이션 에셋은 패키지에서 엔티티로 구워지므로
  `asset` 타입으로 가리킬 수 없습니다.
- 프로젝트당 컴포넌트 정의는 최대 64개, 정의당 필드는 최대 32개입니다.
  빈 `fields`를 갖는 태그 컴포넌트도 사용할 수 있습니다.
- 부착한 값에는 스키마의 모든 필드가 정확히 있어야 합니다. 미등록 컴포넌트·
  필드나 잘못된 타입은 거부합니다.
- 스키마를 수정하면 부착 값에 새 필드의 기본값을 채우고 제거한 필드를 삭제합니다.
  기존 값과 새 타입이 맞지 않으면 트랜잭션 전체를 거부합니다. 같은 트랜잭션에서
  관련 엔티티 값을 함께 수정할 수 있습니다.

스키마와 시스템은 `mir.project.toml`, 부착 값은 `scenes/main.mirscene`에
저장됩니다. 기존 프로젝트에 해당 속성이 없으면 빈 값으로 읽습니다.
스키마는 JSON 기준 512 KiB, 씬은 실제 저장하는 들여쓰기 JSON 기준 4 MiB로 제한됩니다.

## 커스텀 시스템

프로젝트의 시스템은 선언 순서대로 실행된다. 각 시스템은 `query`의 모든 컴포넌트를 가진 엔티티를 처리한다. 앞 시스템에서 성공한 변경은 뒤 시스템에서 읽을 수 있다.

```rust
use mir_script::prelude::*;

/// Move each matching entity at the speed stored in its component.
pub fn on_update(game: &mut Game) {
    if let Some(speed) = game.number("Speed", "value") {
        game.move_by(speed as f32 * game.dt(), 0.0, 0.0);
    }
}
```

## 편집 트랜잭션

`set_sequences` 편집은 `scene` UUID와 `sequences` 배열을 받는다. 씬 시작, 논리 입력, UI 버튼, 발판 진입, 문 열림, 목표 도달, 애니메이션 종료, 센서, 충돌, 신호, 사용자 이벤트(`user_event`)를 조건으로 삼는다. 조건이 처음 성립한 틱에 상대 틱 0의 큐를 실행한다. 동일한 틱은 배열 순서를 따른다. `fixed_tick`과 `minimum_gap` 제약을 위반하면 씬과 시퀀스 이름이 포함된 오류로 편집 전체가 거부된다. `Trace::preview_at`은 기록한 입력을 독립 월드에서 재생해 특정 틱의 장면을 복원한다.

모든 편집은 프로젝트 ID, 기준 revision, 요청 ID, 라벨과 `operations`를 갖는
트랜잭션으로 전달합니다. 관련 변경은 한 트랜잭션에 묶습니다. 검증 전에는
문서를 바꾸지 않으며 커스텀 정의·값·시스템 변경도 Undo/Redo를 지원합니다.

| `type` | 추가 속성 | 동작 |
| --- | --- | --- |
| `create` | `entity` | 엔티티 생성 |
| `update` | `entity` | 엔티티 전체 교체. 기존 속성을 보존해야 함 |
| `delete` | `id` | 엔티티와 자손 삭제 |
| `set_sound_clip` | `path`, `clip` | 사운드 파일의 시작·끝·중단점(초) 및 반복 설정 교체 |
| `write_script` | `path`, `source` | 스크립트 추가·교체 |
| `rename_project` | `name` | 프로젝트 이름 변경 |
| `update_settings` | `settings` | 게임 타이틀·아이콘·용량 설정 교체 |
| `register_texture` | `id`, `texture` | 준비된 PNG 메타데이터 등록. 같은 ID의 다른 내용은 거부 |
| `define_component` | `name`, `definition` | 스키마 추가·교체와 부착 값 마이그레이션 |
| `delete_component` | `name` | 스키마와 해당 부착 값 삭제 |
| `define_event` | `name`, `definition` | 사용자 이벤트 선언 추가·교체 |
| `delete_event` | `name` | 사용자 이벤트 선언 삭제. 규칙이나 그래프가 받고 있으면 거부 |
| `upsert_system` | `system` | 시스템 추가·교체. 기존 순서는 유지 |
| `delete_system` | `name` | 시스템 삭제 |
| `reorder_systems` | `names` | 모든 시스템 이름을 한 번씩 나열한 순서로 교체 |

## 표준 컴포넌트

스키마 v2부터 엔진이 정의한 동작도 엔티티의 `components`에 `mir.` 이름공간 키로 저장합니다. 커스텀 컴포넌트 이름에는 `.`을 쓸 수 없으므로 두 종류가 겹치지 않습니다. 표준 컴포넌트는 `mir.audio_volume`, `mir.dash`, `mir.disc_material`, `mir.door_sequence`, `mir.film_grain`, `mir.glow`, `mir.goal_rule`, `mir.npc_follow`, `mir.npc_guard`, `mir.physics_field`, `mir.player_controller`, `mir.pressure_plate`, `mir.scanlines`, `mir.water`입니다. 값은 스키마 v1에서 같은 이름의 엔티티 필드에 있던 객체 그대로입니다. 켜고 끄기만 하는 `mir.glow`, `mir.film_grain`, `mir.scanlines`, `mir.disc_material`은 빈 객체 `{}`이고, `mir.water`는 `{"phase": 0.0}`입니다.

`mir.player_controller.pad_slot`은 로컬 게임패드 번호(0~3)입니다. `"pad_slot": 0`은 첫 번째 패드만 읽고, 필드를 생략하면 키보드·마우스·터치·첫 번째 패드의 기존 혼합 입력을 읽습니다. 패드가 비어 있는 슬롯의 이동·점프·대시는 중립입니다. 여러 플레이어에게 같은 슬롯을 지정하면 같은 입력을 공유합니다. 지정한 플레이어의 애니메이션도 그 슬롯의 입력을 따릅니다. 프로젝트에 패드 바인딩이 없다면 D패드와 왼쪽 스틱으로 이동하고, 아래쪽 버튼으로 점프하며, 왼쪽 버튼이나 오른쪽 어깨 버튼으로 대시합니다.

입력 녹화의 `frame.pad_taps`는 연결된 슬롯에서 틱 사이에 끝난 점프·대시를 담습니다. 0번 슬롯부터 2비트씩 사용하며 하위 비트는 점프, 상위 비트는 대시입니다. 기록할 누름이 없으면 필드를 생략합니다. [두 플레이어 예제와 녹화](../../examples/local-pad-coop/)에서 동시 대시와 독립 점프를 재현할 수 있습니다.


```json
{
  "components": {
    "Speed": { "value": 4.0, "active": true, "label": "플레이어 이동" },
    "mir.player_controller": { "speed": 4.0 },
    "mir.glow": {}
  }
}
```

스키마 v1 프로젝트는 열 때 메모리에서 이 형식으로 바뀌고, 처음 저장할 때 원래 파일을 `.mir/backup/schema-v1/`에 남긴 뒤 v2로 저장합니다. 알 수 없는 `mir.` 키는 거부합니다. `.mircomposition` 파일도 `{"version": 2, "entities": [...]}`로 저장하며, 버전이 없는 이전 파일(엔티티 배열)은 같은 방식으로 변환해 배치합니다.

`delete_component`는 해당 이름을 쿼리하는 시스템이 있으면 거부합니다.
비활성 시스템도 참조에 포함됩니다. 관련 시스템을 먼저 삭제하거나 쿼리를
바꿔야 합니다. 스키마·스크립트·시스템·엔티티 부착을 한 트랜잭션에서
추가할 수 있으며, 마지막 문서 상태를 검증합니다.

엔티티는 영속 UUID인 `id`, `name`, `parent`(UUID 또는 null), `transform`,
`visual`, `body`, `script`(경로 또는 null), `components`를 가집니다.
Transform의 위치·크기는 실수 3개, 회전은 정규화된 `[x,y,z,w]` 쿼터니언이며
항등 회전은 `[0,0,0,1]`입니다. Visual은 null 또는
`{shape:"sprite"|"cube",color:[r,g,b,a],size:[x,y,z],texture:UUID|null}`이고 Body는 null 또는
`{kind:"static"|"dynamic",gravity:9.8}`입니다.

`mir.pressure_plate`는 몸체나 플레이어 컨트롤러가 없는 Sprite에 붙이는 표준 컴포넌트입니다. `{"actor":"<player UUID>","door":"<door UUID>"}`의 두 대상이 있으면 동작합니다. 대상은 같은 씬에 있어야 하며, 하나씩 선택하는 동안 필드를 생략할 수 있습니다.

`texture`는 생략하면 단색입니다. Sprite만 이미지 연결을 지원하며 UUID는
프로젝트 `textures` 레지스트리에 있어야 합니다. 레지스트리 값은
`{name,sha256,width,height}`이고 PNG 원본은 문서에 포함하지 않습니다.
에셋 관리자에서 PNG를 먼저 연결한 뒤 기존 UUID를 다른 Sprite에서 재사용합니다.
AI는 현재 프로젝트 문맥에 있는 이미지 ID를 재사용할 수 있으며 이미지 파일이나
해시를 임의로 만들어 등록할 수 없습니다. 새 Sprite의 흰색 Color는 이미지 원색을
유지하고, 다른 Color는 이미지에 곱해지는 tint입니다.

## MCP 표준 컴포넌트

`list_standard_components`는 엔진 레지스트리의 표준 컴포넌트 14종을 `name`, `schema`, `attachable`로 돌려준다. `schema`는 파일 배치의 컴포넌트 값에 대한 JSON Schema이며 필드의 고정 범위를 담는다. 다른 필드나 씬에 따라 달라지는 조건(경비의 시야 반경은 탐색 반경 이하, 낙하 한계는 시작 위치 아래, 효과음은 같은 씬의 사운드 엔티티)은 편집 검증이 판정한다. `set_standard_component`는 `entity_id`, `name`, `value`를 받아 컴포넌트를 붙이거나 바꾸고, `value: null`이면 제거한다. 다른 쓰기 도구처럼 `project_id`와 `base_revision`을 확인하며 엔진 검증을 통과해야 반영된다. `mir.npc_follow`와 `mir.npc_guard`는 한 엔티티에 함께 둘 수 없다. `set_door_sequence`, `set_npc_follow`, `set_npc_guard`의 값 스키마도 같은 레지스트리에서 만든다. `get_entity`는 표준 컴포넌트를 `components`의 `mir.` 키로 보여 준다.

## MCP 2D 표현 편집

`set_material_program`에 스프라이트 `entity_id`와 줄 단위 `source`를 넘긴다. 입력은 `r g b u v`, 상수와 앞선 이름이다. 지원 연산은 `abs`, `add`, `sub`, `mul`, `min`, `max`, `step`, `mix`다. 마지막 줄은 `out R G B`이며 범위는 0–1로 제한된다. `source: null`로 제거한다. 아래 소스는 스프라이트 오른쪽 절반의 초록 채널만 낮춘다.

```
right step 0.5 u
gain mix 1 0.35 right
green mul g gain
out r green b
```

`set_door_sequence`는 문 `entity_id`에 `ticks`, `camera_offset`, `socket`, `particles`, `seed`, 선택 `sound`를 묶어 적용한다. 소켓은 문 로컬 좌표의 XY다. 음원은 같은 씬에 등록하고 자동 재생과 반복을 끈다. 입력 설정에서 `skip_sequence`에 키를 연결할 수 있다.

`set_frame_intent`는 기존 60Hz 노출의 현재 값으로 원화·홀드·피벗의 제약을 설정한다. 이미 피벗 기준점이 있으면 허용 오차를 바꿔도 기준점은 유지된다. `protected`와 `delegated`는 원본 PNG의 `[X, Y, 너비, 높이]`이다. `markers`의 값은 해당 노출 안에서의 틱 위치다. 보호 영역의 픽셀 해시는 현재 PNG에서 직접 계산한다. GPUI 타임라인의 **창작 제약…**에서도 같은 편집 검사를 사용한다.

`inbetween_frame`에 연속한 원화 두 장 중 앞 노출 인덱스 `left`, 비워진 손 영역의 백킹 PNG ID `backing`, 앞 원화의 손 사각형 `patch`, 뒤 원화의 손 좌상단 `end`, 새 노출의 `ticks`를 넘기면 중간 위치의 PNG 한 장을 받는다. 프로젝트를 바꾸지 않고 결과를 확인할 수 있다. 같은 요청에 미리보기의 `base_revision`과 `sha256`을 각각 `base_revision`, `accept_sha256`으로 전달하면 타임라인에 삽입한다. `sha256`은 픽셀, 작업 대상과 앞뒤 노출, 위치, 길이, 프로젝트 리비전을 묶은 승인값이다. 값이 바뀌면 새 미리보기가 필요하다. `adjusted_png_base64`로 위임 영역 안에서 기존 RGBA 팔레트로 수정한 한 장을 제출할 수 있다. 다음 틱의 순서대로 타임라인에 추가되며 앞뒤 원화의 키·홀드·피벗은 그대로 유지된다.

외부 생성 후보를 승인할 때는 수정 PNG와 함께 `generation.model`, `seed`, `use_terms`, `mask`를 넘긴다. 승인 경로가 마스크 밖 픽셀과 새 RGBA 팔레트의 사용을 검사한다. 승인된 PNG와 생성 정보는 프로젝트에 함께 저장된다. 프로젝트 빌드는 생성 모델에 접속하지 않는다.

인식 모델이 제안한 영역을 기록하려면 `set_frame_intent.intent.recognition`에 같은 출처 필드를 전달한다. 인식 결과는 위임 영역 안의 마스크 기록이며 원화 픽셀과 타이밍을 바꾸지 않는다. 생성 후보의 오프라인 비교 명령은 `python scripts/compare-local-inbetween.py <lama_fp32.onnx> <sprite.png> <output> --mask 17 13 4 5 --sample 12 13`이다. 스크립트는 정해진 가중치 해시를 검사하고 로컬 CPU에서 실행한다.

`merge_frame_tiles`는 같은 `scene`, 노출 `target`과 `state`에 대해 `base` 및 `incoming`의 `clip`과 `tiles`를 비교한다. `apply: false`는 적용할 편집 또는 충돌을 반환한다. `apply: true`는 충돌이 없는 경우에 한 번의 편집으로 저장한다.

로컬에서 병합 대상 상태나 소유자를 지웠다면 두 모드 모두 `conflicts`를 반환한다. `path`는 공유 에셋이면 `animation_assets/{asset}/states/{state}/clip`, 엔티티에 내장된 애니메이션이면 `entities/{entity}/animation_set/states/{state}/clip`이다. `base`와 `incoming`에 각 클립 전체를 담고 `local`은 `null`로 표시한다. 이름이 같은 새 상태에 덮어쓰지 않으며, 함께 요청한 타일 변경도 적용하지 않는다.

`set_npc_follow`는 작은 독립 2D 스프라이트에 동료 `companion`, `speed`, 정수 셀 단위 `search_radius`를 적용한다. Play에서 로그 진단을 켜면 동료 이탈, 차단, 통행 가능 경로와 재탐색 상태를 확인할 수 있다.

`set_npc_guard`는 같은 종류의 스프라이트에 `waypoints`(월드 XY), `target`, `speed`, `search_radius`, `sight_radius`, `attack_radius`, `attack_interval`(고정 틱), `attack_signal`(신호 채널)을 설정한다. 선택적 `detect_signal`과 `lose_signal`은 목표의 감지 상태가 바뀔 때 한 번씩 발생한다. 신호는 다음 틱에 그래프와 Rust의 기존 신호 이벤트로 읽는다.

`set_shared_material`은 머테리얼 ID와 에셋 값을 받고, 선택적으로 현재 씬의 `entity_id`도 받는다. 에셋은 표면 파라미터, 선택적 색상 텍스처, RGB 그래프 또는 프로그램을 갖는다. `program.version = "wgsl"`인 경우 `fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32>`를 제공한다. 스프라이트의 명시적 표면·텍스처·프로그램 설정은 공유 값을 덮어쓴다.

`set_scene_production`에 `post_process`와 `audio_mix` 중 바꿀 항목을 보낸다. 사용자 후처리는 `fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32>`를 제공하고 `sample_previous(uv)`로 이전 패스의 주변 픽셀을 읽을 수 있다. `set_sound_bus`는 `entity_id`를 `music`, `effects`, `dialogue` 중 하나에 연결한다.

2D 씬에서는 월드 스프라이트나 HUD 패널의 `visual.viewport_texture`에 카메라 엔티티 UUID를 지정해 해당 카메라의 렌더 결과를 표시할 수 있다. 이전에 완료된 프레임을 읽으므로 같은 카메라의 출력이 다시 화면에 나타나는 경우에도 GPU 읽기와 쓰기가 충돌하지 않으며 첫 프레임은 검정으로 시작한다. 카메라가 비활성화되거나 현재 뷰에서 캡처되지 않으면 검정으로 표시한다. PNG 텍스처, 사용자 재질, 애니메이션, 나인 슬라이스 및 반복과 동시에 사용할 수 없으며 프리팹의 씬 카메라 참조도 지원하지 않는다. 카메라의 뷰포트와 클립 설정은 창 크기가 바뀌어도 같은 UUID를 참조한다.

`repeat_tile_patch`는 현재 씬의 `layer` 한 개에서 `source` 좌상단과 `size`로 타일 패턴을 고른 뒤 `destination`에 반복한다. `apply: false`는 미리보기, `apply: true`는 한 번의 페인트 트랜잭션이다. 대상에 다른 타일이 있으면 해당 좌표를 반환한다. 원본의 텍스처 ID와 비어 있는 셀을 보존한다.
