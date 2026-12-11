# 관리 콘솔 설계 (WebSocket)

관리 콘솔의 화면과 WebSocket 프로토콜이에요. 저장소, 반입, 사용자, 토큰, 감사 기록, 네트워크를 브라우저 하나에서 다루고,
화면의 숫자와 목록은 WebSocket으로 실시간으로 바뀌어요.
콘솔은 `crates/goatgan-server/console/`이고, 서버의 `/console/`에서 열려요.
[control-ui/prototype.html](control-ui/prototype.html)은 서버 없이 브라우저로 여는 화면 시안이에요. 모의 서버가 붙어요.
[control-ui/variants.html](control-ui/variants.html)에는 다른 화면 시안들이 있어요.

## 1. 누가, 무엇을 위해 쓰나

쓰는 사람은 `admin` 역할의 서버 관리자예요. 개발자는 이 화면을 열 일이 없어요.

평소에는 저장소를 만들고, 파일을 올리거나 반입하고, 사용자와 토큰을 관리해요. 장애 때는 "의존성을 못 받는다"는
연락을 받고 실시간 요청에서 실패한 경로를 찾은 뒤, 외부망 모드를 바꾸거나 캐시를 만료시켜요.
두 경우 모두 화면 전환 없이 목록에서 고르고 옆 패널에서 처리하는 게 목표예요.

스크립트와 CI는 `/api/admin/*` REST를 써요. WebSocket은 사람이 보는 실시간 상태와 그 화면의 버튼만 맡아요.
화면에서 할 수 있는 조치는 REST에도 똑같이 있어야 해요.

## 2. 화면 구성

Linear처럼 세 칸이에요. 왼쪽 메뉴, 가운데 목록, 오른쪽 속성 패널이에요. 목록에서 줄을 고르면 오른쪽만 바뀌어요.

```
┌──────────────┬──────────────────────────────────────┬─────────────────────────┐
│ K srv-01     │ 저장소  [전체 5][hosted 3]…  [새 저장소] │ 저장소 / maven2          │
│ [찾기    ⌘K] │ maven2 4                             │ maven-releases          │
│ 실시간 요청   │ G maven-public   공개        312건 ~~ │ /repository/…/  [복사]   │
│ 저장소      5│ P maven-central  29 GB      188건 ~~ │ 속성 파일 올리기 권한 …   │
│ 반입        1│▌H maven-releases 2.0 GB      96건 ~~ │ 종류      hosted, maven2 │
│ 망분리 번들   │ H maven-snapshots…                   │ 쓸 수 있는 사람 ci admin │
│ 접근 관리     │                                      │                         │
│ 사용자      4│ raw 1                                │ 최근 5분 요청 ▬▬▬▬       │
│ 토큰        6│ H files                              │ 최근 활동               │
│ 감사 기록     │                                      │                         │
│ 서버         │                                      │                         │
│ 네트워크와 설정│                                      │                         │
│ 업데이트      │                                      │                         │
│ ● 외부망 연결됨│                                      │                         │
│ ● 콘솔 실시간  │                                      │                         │
└──────────────┴──────────────────────────────────────┴─────────────────────────┘
```

| 메뉴 | 가운데 목록 | 오른쪽 패널 |
|---|---|---|
| 개요 | 로그인하면 처음 보는 화면. 한 칸이고 오른쪽 패널이 없어요. 아래 표 | |
| 실시간 요청 | 최근 요청 200개. 원격, 오류, 업로드로 거를 수 있고 멈춰 둘 수 있어요 | 외부망 모드 스위치와 지금 확인, 최근 5분 결과 비율, 서버 상태 |
| 저장소 | 형식별로 묶은 저장소. 5분 요청 수와 30초 단위 추이. 위쪽 칸에서 찾고, 형식 머리글을 눌러 묶음을 접어요 | 탭: 속성, 파일(proxy는 캐시 파일), 올리기(파일 등록으로 가는 버튼, maven2·raw hosted), 캐시 관리(proxy), 정리(proxy, maven2 hosted), 권한, 설정, 클라이언트 설정 |
| 파일 등록 | 파일을 놓으면 종류(npm 패키지, Maven 파일, 저장소 묶음, 일반 파일)를 알아보고 넣을 hosted 저장소와 이름을 정해 한 번에 등록해요. 아래에 반입, 캐시 만료, 정리, 블롭 GC, 번들 작업과 진행률. 정리는 그 저장소의 정리 탭, GC는 네트워크와 설정, 번들은 번들 메뉴로 가요 | 서버 폴더 반입: 저장소 고르기, 폴더 경로, 앞에서 뺄 폴더 수 |
| 망분리 번들 | 번들 작업(내보내기, 가져오기)과 서버의 번들 폴더 파일 | 탭: 내보내기(저장소, 경로 접두사, 기간, 나누기, 이름), 가져오기(파일 올리기, 번들 폴더, 서버 경로와 저장소 대응). 작업을 고르면 진행률과 결과, 파일을 고르면 내려받기·가져오기·삭제 |
| 사용자 | 사용자, 역할, 따로 준 권한 수, 토큰 수 | 역할, 저장소 권한, 토큰, 비밀번호 바꾸기, 삭제 |
| 토큰 | 모든 토큰, 범위, 만료, 마지막 사용. 값을 보관한 토큰은 "보관" 표시 | 새 토큰 만들기(값 보관 선택), 또는 고른 토큰의 실제 권한, 보관한 값 보기(비밀번호 다시 확인), 폐기 |
| 감사 기록 | 실시간으로 쌓이는 기록. 분류와 검색 | 고른 기록의 자세한 내용과 원본 |
| 네트워크와 설정 | 외부망 모드, 블롭 GC(미리보기와 회수), 원격 확인 설정, 서버 정보. 오른쪽 패널 없이 한 칸 | |
| 업데이트 | 지금 버전, 올린 업데이트 패키지의 미리보기와 적용·예약·취소, 패키지 올리기, 마지막 결과, 원격 업데이트를 켜는 방법([architecture.md](architecture.md) 14.5). 오른쪽 패널 없이 한 칸 | |

* 개요(`#/overview`, 주소에 화면이 없을 때의 기본)는 콘솔이 이미 구독하는 주제만으로 그려요. 서버에 따로 묻지 않아요.

  | 부분 | 내용 |
  |---|---|
  | 머리 숫자 | 저장소 수(hosted, proxy, group별), 저장한 파일 수와 용량, 최근 5분 요청 수와 캐시에서 바로 낸 비율, 사용자 수와 토큰 수(30일 안에 만료되는 수) |
  | 최근 5분 요청 | 30초 칸 10개의 막대와 결과별(캐시, 원격, 업로드, 오래된 캐시, 없음, 오류) 비율 막대. 범례에 수와 비율을 함께 적어요 |
  | 서버 | 외부망 상태, 켜진 지, 버전, 진행 중인 작업 |
  | 처음 할 일 | 저장소가 하나도 없을 때만. 저장소, 사용자, 토큰 만들기로 가는 링크 |
  | 용량이 큰 저장소, 요청이 많은 저장소 | 각 6개까지 가로 막대. 줄을 누르면 그 저장소로 가요 |
  | 최근 활동 | 감사 기록 6개 |

  * 합계와 막대는 서버가 요청마다 한 번 센 `total`이에요. `requests` 스냅숏과 `repos`의 2초 `stats` 갱신에 실려 와요.
    저장소 순위는 저장소마다 센 수라, group으로 온 요청은 group과 멤버 둘 다에 들어가요.
  * 결과 색은 위 "요청 결과 분류"와 같고, 비율 막대에서는 이웃한 색이 구분되도록 캐시, 원격, 업로드, 오래된 캐시, 없음, 오류 순서로 놓아요.
* 새 저장소와 새 사용자는 대화상자로 만들어요. 만들고 나면 그 항목을 고른 상태로 옮겨 가요.
* 저장소 찾기 칸은 띄어쓰기로 나눈 낱말이 모두 들어 있는 저장소만 남겨요. 이름, 형식, 종류, proxy 주소, group 멤버에서 찾아요.
  Esc로 비워요. 형식 묶음은 머리글을 눌러 접고, 접은 묶음은 이 브라우저(`localStorage`)에 기억해요.
  찾는 중에는 접은 묶음도 펼쳐서 보여 줘요. 저장소가 수십 개를 넘으면 쓰는 형식만 펼쳐 두는 용도예요.
* ⌘K(Windows는 Ctrl K)로 찾기 창을 열어 메뉴, 저장소, 사용자로 바로 가거나 새로 만들기를 실행해요.
* 주소의 `#/repos/maven-releases/files` 같은 경로가 화면 상태예요. 새로 고치거나 링크를 보내도 같은 화면이 열려요.
* 연결이 끊기면 위에 노란 띠로 이유와 다시 붙을 때까지 남은 초를 띄우고, 바꾸는 버튼을 모두 흐리게 잠가요.
  숫자와 목록은 지우지 않아요. 빈 화면보다 끊기기 직전 값이 장애 때 더 쓸모 있어요.

### 되돌릴 수 없는 조치

| 조치 | 확인 방식 |
|---|---|
| 저장소 삭제 | 저장소 이름을 그대로 적어야 버튼이 켜져요. 지워질 파일 수와 용량을 먼저 보여줘요 |
| 파일 삭제 | 패널 안에서 한 번 더 눌러요. proxy는 "캐시에서 빼기"라 다시 받을 수 있다고 알려줘요 |
| 번들 파일 삭제 | 패널 안에서 한 번 더 눌러요. 이미 가져온 저장소의 파일은 그대로라고 알려줘요 |
| 캐시 만료 | 대상 개수를 먼저 세어 보여주고 한 번 더 눌러요 |
| 정리 | 미리보기로 지울 파일 수, 용량, 규칙별 수, 처음 20개 경로를 보여주고 한 번 더 눌러요. 주기 실행이 저장하자마자 돌 정책이면 저장할 때도 같은 내용을 보여줘요 |
| 블롭 GC 회수 | 미리보기(dryRun)를 먼저 돌리고, 그 결과에 회수할 것이 있을 때만 "회수하기"가 나와요 |
| 사용자 삭제, 토큰 폐기 | 한 번 더 눌러요. 그 토큰을 쓰는 빌드가 바로 실패한다고 알려줘요 |
| 외부망 모드 | 확인하지 않아요. 같은 스위치로 바로 되돌릴 수 있어요 |

### 요청 결과 분류

서비스가 이미 구분하는 경로를 그대로 화면 분류로 써요(`Service::get` 흐름, 아키텍처 문서 3.1).

| 결과 | 뜻 | 색 |
|---|---|---|
| `hit` | 캐시 또는 hosted에서 바로 제공 | 초록 `#1A9E5C` |
| `fetch` | 원격에서 받아 와 저장 후 제공 (200, 304 갱신 포함) | 남색 `#4B4FD6` |
| `stale` | 원격 실패·오프라인이라 만료된 캐시 제공 | 황토 `#C98A12` |
| `miss` | 404 또는 네거티브 캐시 | 회색 `#A1A1AA` |
| `upload` | PUT/DELETE 성공 | 청록 `#0E9AA7` |
| `error` | 401/403/409/502/500 | 빨강 `#D93636` |

## 3. 연결과 인증

### 3.1 콘솔 로그인

브라우저는 로그인해서 받은 세션 쿠키로 붙어요.

* 사용자가 한 명도 없으면 로그인 대신 "첫 관리자 만들기" 화면이 나와요. `GET /api/admin/me`가 401이고 `GET /api/setup`이
  `{ "open": true }`일 때예요. 설정 코드(데이터 폴더의 `setup.code`), 아이디, 비밀번호를 받아 `POST /api/setup`으로 만들고,
  같은 값으로 `POST /api/admin/login`을 불러 바로 개요 화면으로 들어가요([architecture.md](architecture.md) 4.5).

| 경로 | 하는 일 |
|---|---|
| `POST /api/admin/login` | 본문 `{ username, password }`. 맞으면 200 `{ username, role }`과 세션 쿠키. 틀리면 401(`unauthorized`), admin이 아니면 403(`forbidden`, 쿠키 없음), 너무 많이 틀리면 429(`throttled`, `Retry-After`) |
| `POST /api/admin/logout` | 세션을 지우고 쿠키를 비워요(204). 그 세션으로 붙은 콘솔 연결은 `4401`로 닫아요 |
| `GET /api/admin/me` | 쿠키(또는 `Authorization`)의 주인 `{ username, role }`. admin만 200이에요 |

* 쿠키는 `goatgan_session=<무작위 32바이트>; Path=/; Max-Age=43200; HttpOnly; SameSite=Strict`이고,
  `server.baseUrl`이 `https://`이거나 앞단 프록시가 `X-Forwarded-Proto: https`를 보내면 `Secure`를 붙여요.
* 세션은 로그인하고 12시간 동안 유지돼요. 중간에 늘리지 않아요.
* **세션은 DB(`console_sessions`, `migrations/0001_init.sql`)에 둬요.** 쿠키 값은 저장하지 않고
  토큰처럼 SHA-256만 둬요. 이렇게 정한 이유예요.
  * 서버를 다시 시작해도(패키지 업그레이드, 서비스 재시작) 로그인이 이어져요. 콘솔은 끊겼다가 쿠키로 바로 다시 붙어요.
    메모리에 두면 재시작할 때마다 모든 관리자가 다시 로그인해야 해요.
  * 로그아웃과 비밀번호 변경으로 세션을 확실히 끝낼 수 있어요. 서명한 쿠키만 쓰면 서버에 기록이 없어서
    한 번 나간 쿠키를 만료 전에 무를 수 없어요.
  * 사용자를 지우면 외래 키로 세션도 함께 지워져요. 역할은 요청마다 DB에서 다시 읽어서, admin에서 빠지면 다음 요청부터 403이에요.
  * 관리자 몇 명이 쓰는 화면이라 요청마다 한 번 하는 조회 비용은 문제가 되지 않아요. 만료된 줄은 로그인할 때 지워요.
* 로그인 실패는 제한기로 늦춰요(`src/throttle.rs`). 같은 클라이언트 주소와 아이디로 5번까지는 그냥 실패하고,
  그다음부터 1초, 2초, 4초…, 최대 5분을 기다려야 해요. 주소 하나에서 1분에 40번 넘게 틀리면(아이디가 달라도) 그 1분이 끝날 때까지 막아요.
  15분 동안 조용하면 처음부터 세요. 막힌 동안에는 비밀번호를 확인하지 않아서 Argon2 비용도 들지 않아요.
  없는 아이디도 같은 시간을 들여 확인해서 응답 시간으로 아이디가 있는지 알 수 없어요.
  * 확인 중인 시도는 앞으로 생길 수 있는 실패로 세요. 앞선 시도가 모두 틀렸을 때 한도를 넘을 수 있는 시도는 거절하지 않고
    앞선 확인이 끝나기를 기다려요. 그래서 한꺼번에 보낸 추측도 서로를 세고, 맞는 비밀번호를 한꺼번에 보낸 요청(mvn의 병렬
    다운로드 등)은 차례만 기다려요.
  * IPv6는 /64를 한 클라이언트로 세요. 아이디는 DB가 비교하는 대로 세서, 끝에 붙인 공백은 다른 아이디가 아니에요.
    64바이트보다 긴 아이디는 앞 64바이트로 세요(그보다 긴 아이디는 없어요).
  * Argon2 확인은 CPU 코어 수만큼만 동시에 돌고, 나머지는 차례를 기다려요. 한 번에 19 MiB를 써서 동시 요청이 메모리를 다 쓰지 못해요.
* 같은 제한기가 다른 모든 경로의 `Authorization: Basic 아이디:비밀번호`도 세요(스크립트, mvn, npm, `/api/console/ticket`).
  콘솔 로그인과 Basic은 한 계산에 함께 들어가서, 둘을 번갈아 써도 피할 수 없어요. 막힌 Basic 요청은 429와 `Retry-After`를
  받아요(본문은 다른 저장소 오류처럼 한 줄 글). 토큰(`goatgan_...`)은 추측할 수 없을 만큼 길어서 세지 않아요.
  클라이언트 주소는 앱 전체 미들웨어(`client_scope`, `src/http.rs`)가 요청마다 정하고, 인증은 `client_addr::current()`로 읽어요.
* 스로틀링의 클라이언트 주소는 `src/client_addr.rs`의 한 함수로 정해요. 감사 기록(`console.login`의 대상)과
  로그인 실패·콘솔 연결 로그(`client=`)도 같은 주소를 써요.
  * 기본값은 아무도 믿지 않아요. TCP 상대 주소가 클라이언트예요. 클라이언트가 `X-Forwarded-For`를 꾸며 보내도 바뀌지 않아요.
  * 리버스 프록시 뒤라면 `server.trustedProxies`에 프록시 주소나 CIDR(`10.0.0.5`, `172.16.0.0/12`, `fd00::/8`)을 적어요.
    상대 주소가 이 목록에 있을 때만 `X-Forwarded-For`를 오른쪽부터 읽어서, 목록에 없는 첫 주소를 클라이언트로 봐요.
    왼쪽은 클라이언트가 직접 적을 수 있는 부분이라 믿지 않아요. 헤더가 없으면 프록시 주소, 모두 프록시면 가장 먼 프록시예요.
    주소로 읽을 수 없는 항목을 만나면 거기서 멈추고 바로 오른쪽(마지막으로 믿은 프록시) 주소를 써요.
  * `Forwarded`(RFC 7239) 헤더는 읽지 않아요. nginx, HAProxy, Traefik, Caddy가 기본으로 보내는 것은 `X-Forwarded-For`예요.
* 프록시 뒤에서 쿠키와 `Origin`: `server.baseUrl`을 브라우저가 보는 외부 주소(`https://repo.example.com`)로 적어요.
  WebSocket의 `Origin` 검사가 이 값과 비교하고, `https://`이면 쿠키에 `Secure`가 붙어요. TLS를 끝내는 프록시가
  `X-Forwarded-Proto: https`를 보내도 `Secure`가 붙어요. 이 헤더는 신뢰 설정과 상관없이 봐요. 꾸며도 그 요청의 쿠키가
  HTTPS에서만 쓰이게 될 뿐이라 다른 사람에게 영향이 없어요.
* 로그인과 로그아웃은 감사 기록에 남아요(`console.login`, 대상은 클라이언트 주소. `console.logout`).

### 3.2 WebSocket 연결

* 주소: `GET /api/console/ws` (같은 출처). 서브프로토콜 `goatgan.console.v1`을 요구하고, 없으면 거부해요.
* 인증은 셋 중 하나예요. 티켓, `Authorization` 헤더, 세션 쿠키 순서로 봐요.
  * 세션 쿠키: 브라우저 콘솔이 쓰는 방법이에요. 업그레이드 요청의 `Origin`이 `server.baseUrl`과 다르면 403으로 거부해요
    (쿠키 기반 WebSocket의 교차 출처 탈취 방지). 쿠키로 붙을 때는 `Origin`이 꼭 있어야 해요. 브라우저는 늘 보내요.
    요청이 간 호스트 이름 그대로의 `Origin`도 받지만, `server.baseUrl`이 HTTPS면 그 `Origin`도 HTTPS여야 해요.
  * 스크립트는 업그레이드 요청에 `Authorization` 헤더(Basic 또는 `goatgan_` 토큰)를 그대로 실어도 돼요.
  * 헤더를 못 붙이는 클라이언트는 `POST /api/console/ticket`(Basic 또는 `goatgan_` 토큰)으로 30초짜리
    일회용 티켓을 받아 `Sec-WebSocket-Protocol: goatgan.console.v1, ticket.<값>`으로 보내요.
    토큰을 URL 쿼리에 넣지 않아요(프록시 로그에 남기 때문이에요).
* 권한: 연결 시점의 `Principal`을 연결 수명 동안 유지해요. 관찰은 `admin` 역할이 필요하고,
  조치도 `admin`이에요. 토큰으로 붙은 경우 유효 권한은 **소유자 역할과 스코프의 교집합**이에요([architecture.md](architecture.md) 3.7).
* 서버가 연결을 `4401`로 닫는 때: 사용자의 역할이나 비밀번호가 바뀔 때, 사용자를 지울 때(그 사용자의 모든 연결),
  토큰을 폐기할 때(그 토큰으로 붙은 연결), 로그아웃할 때(그 세션으로 붙은 연결. 같은 브라우저의 다른 탭도 같은 세션이에요).
  비밀번호를 바꾸면 그 사용자의 세션도 모두 지워서, 바꾼 사람이 자기 자신이면 새 비밀번호로 다시 로그인해요. 토큰은 그대로 써요.
  * 폐기 알림은 자격 증명을 확인하기 전부터 받아요. 확인과 연결 사이, 티켓을 받고 쓰기 전에 폐기돼도 연결은 열리자마자 `4401`로 닫혀요.
  * 다른 프로세스가 바꾼 것(`goatgan reset-password`)은 알림이 오지 않아서, 연결이 ping마다(20초) 사용자의 역할과
    비밀번호 해시를 DB에서 다시 읽어 처음과 다르면 `4401`로 닫아요.
* 세션이 만료돼도 이미 붙은 연결은 닫지 않아요. 끊겼다 다시 붙을 때 401이 나서 로그인 화면으로 가요.

### 3.3 HTTP 요청의 쿠키 인증

화면의 업로드(`PUT /repository/...`, `POST /api/admin/uploads`, Maven 좌표 업로드)는 HTTP로 가고, 세션 쿠키로 인증해요.

* `Authorization`과 `X-NuGet-ApiKey`가 없을 때만 쿠키를 봐요. 만료되거나 없는 세션은 익명으로 다뤄서, 오래된 쿠키가 익명 읽기를 막지 않아요.
* **CSRF**: 쿠키로 인증하는 쓰기 요청(GET, HEAD, OPTIONS가 아닌 것)은 `X-Requested-With: goatgan` 헤더가 있어야 해요.
  없으면 403이에요. 다른 출처의 페이지는 이 헤더를 붙이면 사전 요청(preflight)이 필요한데, 서버는 CORS를 허락하지 않아요.
  `SameSite=Strict`와 함께 이중으로 막아요. `Authorization` 헤더가 있는 요청은 상관없어요.
* `X-Requested-With: goatgan`이 붙은 요청의 응답에서는 `WWW-Authenticate`를 빼요. 그래야 세션이 끝났을 때 브라우저가 자체 비밀번호 창을
  띄우지 않고 콘솔이 로그인 화면을 보여줘요.

### 3.4 화면 파일

* `/`는 콘솔에 로그인한 관리자와 첫 관리자를 만들기 전에는 `/console/`로, 그 밖에는 공개 저장소를 보여 주는 `/browse/`로 보내요(303). `/console/`에서 `index.html`, `console.css`, `console.js`, 글꼴을 내보내요.
  모두 `include_bytes!`로 바이너리에 들어 있어요(`src/console/assets.rs`). Node 빌드 도구 없이 바닐라 JS와 CSS예요.
* 캐시: 페이지, 스크립트, 스타일은 `Cache-Control: no-cache`와 ETag라서 매번 확인하고 안 바뀌었으면 304예요.
  업그레이드하면 바로 새 화면이 떠요. 글꼴은 파일 이름에 버전이 있어서 `public, max-age=31536000, immutable`이에요.
* 페이지에는 `Content-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; …; frame-ancestors 'none'`을
  붙여요. 외부 주소는 하나도 부르지 않아요.
* 글꼴: Pretendard Variable 1.3.9(`orioncactus/pretendard`), Geist Mono Variable 1.3.1(`vercel/geist-font`, npm `geist`).
  둘 다 SIL Open Font License 1.1이고, 라이선스 파일을 글꼴 옆에 두고 함께 내보내요(`/console/fonts/OFL-*.txt`).

## 4. 메시지 프로토콜

모든 메시지는 JSON 텍스트 프레임 하나이고, `type`으로 구분해요.

### 4.1 서버 → 클라이언트

```jsonc
// 연결 직후 한 번
{ "type": "hello", "v": 1, "server": { "name": "srv-01", "version": "0.3.0" },
  "user": { "name": "admin", "role": "admin" }, "formats": ["maven2", "npm", "nuget", "raw"], "heartbeatSec": 20 }

// 구독한 주제의 현재 상태 전체. 구독 직후와 다시 맞춤이 필요할 때 보내요.
{ "type": "snapshot", "topic": "network", "seq": 41, "data": { /* 주제별 */ } }

// 상태 변화. seq는 주제마다 1씩 늘어요.
{ "type": "event", "topic": "requests", "seq": 1042, "data": { /* 주제별 */ } }

// 명령에 대한 응답 (id로 짝지음)
{ "type": "reply", "id": "c7", "ok": true, "data": { "removed": 128 } }
{ "type": "reply", "id": "c8", "ok": false,
  "error": { "code": "forbidden", "message": "admin 권한이 필요해요" } }

// 서버가 따라잡지 못해 이벤트를 버렸을 때. 클라이언트는 해당 주제를 다시 구독해요.
{ "type": "resync", "topics": ["repos"] }
```

### 4.2 클라이언트 → 서버

```jsonc
{ "type": "subscribe", "topics": ["service", "network", "repos", "requests", "jobs", "users", "tokens", "audit"] }
{ "type": "unsubscribe", "topics": ["requests"] }
{ "type": "command", "id": "c7", "name": "cache.invalidate",
  "args": { "repo": "maven-central", "prefix": "org/springframework/" } }
```

하트비트는 WebSocket Ping/Pong 프레임을 써요(JSON 메시지가 아니에요). 서버가 20초마다 Ping을 보내고,
45초 동안 Pong이 없으면 `1008`로 닫아요. 브라우저는 Pong을 자동으로 보내요.

### 4.3 주제

| 주제 | 성격 | snapshot `data` | event `data` |
|---|---|---|---|
| `service` | 상태, 최신값만 의미 | `{ state, startedAt, inflight, endpoint }` (`running`/`draining`, `endpoint`는 `GET /api/admin/server/endpoint`와 같은 모양) | 같은 모양 |
| `network` | 상태 | `network::Status` 그대로 (`mode`, `offline`, `lastProbe`, `lastError`) | 같은 모양 |
| `repos` | 상태 | `[{ name, format, kind, storage?, createdAt, active, settings, stats, cache }]` (`storage`는 group에 없음) | `{ op: "stats", items: [{ name, stats, cache }], total }` 2초마다(`total`은 요청마다 한 번 센 합계), `{ op: "upsert", repo }`(만들기, 바꾸기, 비활성화와 활성화, 파일 삭제, 네거티브 캐시 비우기, 반입이 끝날 때), `{ op: "delete", name }` |
| `requests` | 흐름, 손실 허용 | `{ recent: [...최근 200개], total }` | `{ at, repo, via?, method, path, outcome, status, ms, bytes }` 또는 `{ dropped: n }` |
| `jobs` | 상태 | `[{ id, name, repo, detail, state, done, total, by, startedAt, finishedAt?, result?, error? }]` (끝난 작업 포함 최근 100개) | 같은 모양 하나 |
| `users` | 상태 | `[{ username, role, createdAt, displayName, email, perms: [{ repo, perm }] }]` (`displayName`, `email`은 없으면 `""`) | `{ op: "upsert", user }`, `{ op: "delete", username }` |
| `tokens` | 상태 | `[{ id, username, name, scopes, createdAt, expiresAt, lastUsedAt, kept }]` | `{ op: "upsert", token }`, `{ op: "delete", id }` (사용자를 지우면 그 사용자의 토큰마다 하나씩) |
| `audit` | 흐름, 손실 없음 | `{ recent: [...최근 300개] }` | `{ id, at, username, action, target }` |

* `stats`는 최근 5분 이동 창의 결과별 개수(`hit`, `fetch`, `stale`, `miss`, `upload`, `error`)와
  30초 단위 요청 수 10개짜리 `series`예요. 저장소 목록의 추이 선이 이 값으로 그려져요.
* `settings`에 원격 비밀번호는 넣지 않아요. 바꿀 때만 명령으로 보내고, 비워 보내면 기존 값을 유지해요.
* `tokens`의 `scopes`는 이름 배열이에요. 저장소 스코프는 `repo:<이름>:<동작>`으로 오고, 지운 저장소의 것은 빠져요.
* 공개 범위는 `settings.anonymousRead`(항상 있어요)와 `settings.visibility`(숨김일 때만 `"hidden"`)예요. 그래서 화면은
  `visibility`가 없으면 `anonymousRead`로 공개와 비공개를 가려요. `active: false`면 비활성 저장소예요
  ([architecture.md](architecture.md) 3.4).
* `tokens`에는 토큰 값도 해시도 없어요. 토큰 값은 `tokens.create`의 `reply`로 만든 연결에만 한 번 가요.
* `cache`는 `{ assets, bytes, negative }`예요.
* `requests`의 `via`는 그룹 저장소가 실제로 응답한 멤버 이름이에요.
  여러 멤버의 문서를 병합했으면(maven-metadata, npm packument, Cargo 인덱스) 결과를 가장 잘 드러내는 멤버예요(`stale` > `fetch` > `hit` 순서).
  포맷이 직접 만드는 응답(NuGet registration 등)도 그 응답을 만들려고 읽은 문서의 결과와 `via`를 따라요.
* `requests` 이벤트의 `path`는 저장소 안 경로만 보내요. 쿼리 문자열과 인증 헤더는 보내지 않아요.
* `jobs`의 `id`는 숫자예요. `state`는 `running`, `done`, `failed`, `cancelled`이고, `name`은 작업 종류
  (`cache.invalidate`, `import.dir`, `import.archive`, `cleanup.run`, `gc`, `blobs.verify`, `bundle.export`, `bundle.import`)예요. `detail`은 캐시 만료면 접두사, 반입이면 서버 폴더나
  올린 파일 이름이에요. 진행 중 이벤트는 작업마다 1초에 4번까지 보내요. 끝나면 `result`에 만료 작업은
  `{ expired }`, 반입은 `{ imported, skipped, failed, errors? }`가 담기고, 실패하면 `error`에 이유가 담겨요.
* `tokens`의 `kept`는 값을 보관해서 `tokens.reveal`로 다시 볼 수 있는 토큰이에요([architecture.md](architecture.md) 3.7 "토큰 값 보관").
* `tokens`의 `lastUsedAt`은 그 토큰으로 인증한 마지막 시각이에요. DB 쓰기를 줄이려고 토큰마다 1분에 한 번만 고쳐 적고,
  바뀌어도 이벤트는 보내지 않아요(다음 snapshot에 보여요).
* 저장소를 지우면 그 저장소에 권한을 받았던 사용자마다 `users`의 `upsert`가 가요(권한이 함께 지워지니까요).

### 4.4 명령

| 이름 | 인자 | 결과 `data` | 비고 |
|---|---|---|---|
| `network.setMode` | `{ mode }` | `network::Status` | REST `PUT /api/admin/network`와 같은 코드 경로 |
| `network.probe` | `{}` | `network::Status` | 자동 모드에서 바로 한 번 확인 |
| `server.setEndpoint` | `{ listen?, baseUrl? }` | `endpoint::Current` | 듣는 주소와 서버 주소를 바꿔요([architecture.md](architecture.md) 8.2). `null`이나 설정 파일과 같은 값은 설정 파일 값으로 되돌려요. 새 `listen`을 열지 못하면 `bad_request`이고 아무것도 바뀌지 않아요. 성공하면 `service` 주제로 새 `endpoint`를 보내요. REST `PUT /api/admin/server/endpoint`와 같은 코드 경로 |
| `server.firewall` | `{}` | `firewall::Status` | `{ firewall, scope, port, allowed, canChange, note }`. OS 방화벽이 다른 PC의 접속을 허용하는지 확인해요(8.2 "방화벽"). REST `GET /api/admin/server/firewall` |
| `server.setFirewall` | `{ allow }` | `firewall::Status` | 규칙을 더하거나 지워요. 권한이 없거나 다룰 방화벽이 없으면 `bad_request`. REST `PUT /api/admin/server/firewall` |
| `repo.create` | `{ name, format, kind, storage?, settings }` | `{ name }` | 이름 규칙, 중복(`conflict`), storage(설정에 있는 이름, group은 받지 않음, 없으면 `default`), proxy 주소, group 멤버 형식, 룰 덮어쓰기를 확인해요 |
| `repo.update` | `{ name, settings, clearSecret? }` | `{}` | 이름, 형식, 종류는 바꿀 수 없어요. 원격 비밀번호를 비워 보내면 같은 출처의 원격 주소에서는 기존 값을 유지해요. 공개 범위는 `settings.visibility`(`public`, `hidden`, `private`)나 `anonymousRead`로 보내요. 둘이 어긋나면 `bad_request`. 비활성 상태는 바꾸지 않아요 |
| `repo.setActive` | `{ name, active }` | `{}` | 저장소를 비활성화하거나 다시 켜요. 비활성 저장소는 모든 요청을 거절하고 group에서도 읽지 않아요. 이미 그 상태면 아무 일도 안 해요. 없으면 `not_found` |
| `repo.delete` | `{ name, detach? }` | `{}` | group이 멤버로 쓰고 있으면 `conflict`예요. `detach`면 그 group들에서 빼고 지워요. group의 유일한 멤버면 `detach`여도 `conflict` |
| `assets.list` | `{ repo, prefix }` | `{ prefix, entries: [{ name, dir, path, size, count?, origin?, by?, at? }], truncated }` | 폴더 한 단계씩 받아요. 폴더 먼저, 이름 순으로 1000개까지이고 더 있으면 `truncated`가 참이에요. group은 `bad_request` |
| `assets.delete` | `{ repo, path }` | `{ removed }` | proxy에서는 캐시에서 빼기예요(감사 `cache.evict`). `path`가 `/`로 끝나면 폴더째. 지울 게 없으면 `not_found` |
| `cache.count` | `{ repo, prefix? }` | `{ assets }` | 만료시키기 전에 대상 개수를 보여주려고 써요 |
| `cache.invalidate` | `{ repo, prefix? }` | `{ jobId }` | proxy만. 만료 시각을 지금으로 바꿔요(블롭은 지우지 않음). 500개씩 나눠 작업으로 실행. 대상이 없으면 `not_found` |
| `negativeCache.clear` | `{ repo }` | `{ removed }` | proxy·group |
| `import.dir` | `{ repo, dir, strip }` | `{ jobId }` | hosted만. 서버의 절대 경로 폴더를 작업으로 반입해요. 폴더가 없으면 `not_found` |
| `import.archive` | `{ repo, uploadId, strip }` | `{ jobId }` | zip이나 tar.gz 본문은 먼저 HTTP로 올리고(아래), 받은 `uploadId`로 반입을 시작해요. `uploadId`는 한 번만 써요. 올린 파일이 zip·tar.gz가 아니면 `bad_request` |
| `bundle.export` | `{ repos?, prefix?, since?, splitSize?, name? }` | `{ jobId }` | 망분리 이송 번들을 서버의 번들 폴더에 써요([architecture.md](architecture.md) 9장). `since`는 Unix 초, `"2026-11-01"`, `"7d"` 등. `splitSize`는 바이트 수나 `"4000M"`. 작업 결과의 `parts[].url`로 내려받아요. 범위에 파일이 없으면 `not_found`, 같은 이름이 있으면 `conflict` |
| `bundle.import` | `{ file \| path, repos?, map?, create? }` | `{ jobId }` | `file`은 번들 폴더의 파일 이름, `path`는 서버의 절대 경로. 어느 파트든 되고 나머지 파트는 같은 폴더에 있어야 해요. 대상 저장소가 hosted면 업로드처럼(redeploy 룰, 메타데이터 다시 만들기), proxy면 캐시로 넣어요. 없는 저장소는 `create`일 때 hosted로 만들고 아니면 `bad_request`. `PUT`으로 올린 파트는 번들의 모든 저장소를 실패 없이 가져오면 지우고 결과 `removed`와 감사 기록(`bundle.delete`)에 남겨요. 실패·취소·일부 저장소만 가져온 때와 `path`, 내보낸 파트는 남겨요 |
| `audit.query` | `{ before?, limit?, user?, actions?, target?, since?, until? }` | `{ entries: [{ id, at, username, action, target }], next }` | `audit` 주제의 300개보다 오래된 기록. 최신순, `limit` 기본 100·최대 500. 더 있으면 `next`에 마지막 `id`, 없으면 `null`. 거르기는 7.1. 감사 기록을 남기지 않아요 |
| `bundle.list` | `{}` | `{ bundles: [{ file, size, modifiedAt, url }] }` | 번들 폴더의 파일, 최근 것부터 |
| `bundle.delete` | `{ file }` | `{}` | 번들 폴더의 파일 하나를 지워요 |
| `jobs.cancel` | `{ jobId }` | `{}` | 파일 사이에서 멈춰요. 이미 넣은 파일은 남고 메타데이터도 다시 만들어요. 끝난 작업이면 아무 일도 안 해요 |
| `users.create` | `{ username, password, role?, displayName?, email? }` | `{}` | 비밀번호는 `security.passwordRules`(기본 8자 이상, [architecture.md](architecture.md) 4.3). 역할을 빼면 `reader`. 아이디나 이메일이 이미 있으면 `conflict` |
| `users.update` | `{ username, role?, password?, displayName?, email? }` | `{}` | 자기 자신의 admin 역할은 뺄 수 없어요(`forbidden`). 마지막 admin도 못 빼요(`conflict`). `displayName`·`email`은 `""`로 지워요. 다른 계정이 쓰는 이메일이면 `conflict`이고 아무것도 바꾸지 않아요 |
| `users.delete` | `{ username }` | `{}` | 자기 자신은 지울 수 없어요(`forbidden`). 토큰과 권한도 함께 지워요 |
| `perms.set` | `{ username, repo, perm }` | `{}` | `perm`은 `read`, `write`, `admin` |
| `perms.revoke` | `{ username, repo }` | `{}` | 역할 기본 권한으로 돌아가요. 준 권한이 없으면 `not_found` |
| `tokens.create` | `{ username, name, scopes?, expiresInDays?, keep? }` | `{ id, token }` | `keep`이 아니면 토큰 값은 이 응답에만 있어요. `keep`이면 값을 서버 키로 암호화해 보관해요. `scopes`를 빼면 `read`, `write`. 쓸 수 있는 값은 `read`, `write`, `admin`, 관리 스코프(`repo:edit` 등), `repo:<이름>:read\|write\|edit`([architecture.md](architecture.md) 3.7). 모르는 값이나 없는 저장소는 `bad_request`. `expiresInDays`가 0이나 없으면 만료 없음 |
| `tokens.reveal` | `{ id, password }` | `{ token }` | `keep`으로 만든 토큰의 값. 비밀번호로 로그인한 콘솔만 되고(토큰으로 붙은 연결은 `forbidden`), 자기 비밀번호를 다시 넣어야 해요. 틀리면 `forbidden`이고 로그인 실패처럼 스로틀링해요. 보관하지 않은 토큰은 `not_found`. REST는 없어요 |
| `tokens.revoke` | `{ id }` | `{}` | 그 토큰으로 붙은 콘솔 연결은 `4401`로 닫아요. 보관한 값도 함께 지워요 |
| `cleanup.preview` | `{ repo, policy? }` | 정리 계획 `{ repo, policy, stored, remove, unused, snapshots, maxSize, sample }` | 아무것도 지우지 않아요. `policy`를 주면 저장된 정책 대신 써요([architecture.md](architecture.md) 10.1). 정책이 없거나 저장소 종류에 맞지 않으면 `bad_request` |
| `cleanup.run` | `{ repo, policy? }` | `{ jobId }` | 정리를 작업으로 실행해요. 결과는 `{ removed, bytes, skipped, … }`. 같은 저장소가 이미 돌고 있으면 `conflict` |
| `update.status` | `{}` | `{ current, remote, helper, installKind, service, staged, scheduled, applying, last, latest, databaseServer }` | 지금 버전, 원격 업데이트를 쓸 수 있는지(`remote`, `helper`), 올라온 패키지, 예약, 적용 중인 요청, 마지막 결과, 메타데이터가 DB 서버에 있는지(`databaseServer`)([architecture.md](architecture.md) 14.5). REST `GET /api/admin/update` |
| `update.apply` | `{ version, at?, password, dbBackedUp? }` | `update.status`와 같아요 | 올라온 패키지를 지금 또는 `at`(Unix 초)에 적용해요. 비밀번호로 로그인한 콘솔만 되고(토큰 연결은 `forbidden`), 자기 비밀번호를 다시 넣어요. `update.remote`가 꺼졌거나 도우미가 없으면 `unavailable`, 실행 중인 작업이 있거나 이미 적용 중이면 `conflict`, 올라온 버전과 다르면 `not_found`. DB 서버를 쓰는데 패키지에 새 마이그레이션이 있으면 `dbBackedUp: true`(운영자가 DB를 백업했다는 확인)가 있어야 하고, 없으면 `db_backup_required` |
| `update.cancel` | `{}` | `update.status`와 같아요 | 예약을 취소하고 올라온 패키지를 지워요. 이미 적용 중이면 `conflict` |
| `gc.run` | `{ dryRun? }` | `{ jobId }` | 블롭 GC([architecture.md](architecture.md) 10.3). `dryRun`이면 세기만 해요. 이미 돌고 있으면 `conflict` |
| `blobs.verify` | `{}` | `{ jobId }` | 모든 블롭을 다시 읽어 sha256 주소와 맞춰 봐요([architecture.md](architecture.md) 3.5). 결과는 `{ scanned, bytes, corrupt, missing, bad }`(`bad[].storage`는 블롭이 있는 storage), 고치거나 지우지 않아요. REST는 `POST /api/admin/blobs/verify`, 감사 기록 `blobs.verify`(대상 없음). 이미 돌고 있으면 `conflict` |
| `rules.reload` | `{}` | `{ formats, custom, repos, enabled }` | `formats.extraDir`의 사용자 룰셋을 다시 읽고 저장소마다 룰과 `ruleOverrides`를 다시 적용해요. [architecture.md](architecture.md) 8.3의 SIGHUP, REST `POST /api/admin/rules/reload`와 같은 동작이에요. 룰셋이 틀렸거나 덮어쓰기가 맞지 않으면 `bad_request`, 쓰고 있는 룰셋이 없어졌으면 `conflict`이고 이때는 아무것도 바뀌지 않아요. `custom`은 사용자 룰셋 이름, `enabled`는 다시 살아난 저장소예요 |

파일 본문은 WebSocket으로 보내지 않아요. 큰 파일이 연결 하나를 막으면 실시간 이벤트가 밀리기 때문이에요.

* 한 파일 올리기는 클라이언트가 쓰는 주소 그대로 `PUT /repository/{repo}/{path}`예요. 진행률은 XHR 업로드 이벤트로 그려요.
  Maven 좌표로 올리면 콘솔이 경로를 만들어 같은 PUT을 보내고, pom이 없으면 최소 pom도 하나 더 보내요.
* zip 반입은 `POST /api/admin/uploads?name=<파일 이름>`으로 본문을 임시 파일에 받아
  `{ uploadId, kind, size, expiresIn }`을 돌려주고, 이어서 `import.archive` 명령으로 작업을 시작해요.
  형식은 확장자가 아니라 본문 앞 바이트로 알아봐요(zip, gzip). 아무도 반입하지 않은 업로드는 1시간 뒤 지워요.
* Maven 좌표로 올릴 때 서버가 경로를 만들고 pom도 만들어 주는 `POST /api/admin/repos/{name}/upload/maven`도 있어요.
* `POST /api/admin/uploads?name=<파일 이름>`은 어떤 파일이든 받아 한 시간 보관하고, `detected`로 종류를 알려 줘요
  (`npm`, `maven`, `archive`, `file`).
* 올린 파일은 반입·등록에 쓰면 바로 지워요. 쓰지 않을 업로드는 `DELETE /api/admin/uploads/{id}`로 지우고(콘솔에서 목록에서 뺄 때),
  남은 것은 한 시간 뒤에 지워요.
* `POST /api/admin/uploads/{id}/register` `{ repo, as, ... }`는 올린 파일을 hosted 저장소에 등록해요. `as`는
  `npm`(`npm publish`와 같은 규칙), `maven`(`groupId`, `artifactId`, `version`, `packaging`, `classifier`, `generatePom`),
  `path`(`path`) 중 하나예요. 성공해야 `uploadId`가 사라져요.
  좌표는 쿼리(`groupId`, `artifactId`, `version`, `packaging`, `classifier`, `generatePom`)로, 파일은 본문으로 보내요.
  `generatePom=true`이고 분류자가 없으며 그 버전에 pom이 아직 없을 때만 최소 pom을 함께 저장해요.
* 결과는 다른 명령과 같아요. `repos`의 `upsert`, `jobs`, `audit` 이벤트가 모든 연결에 가요.

* 모든 명령은 감사 로그에 남겨요(`audit_log`, REST와 같은 `action` 이름). 비밀번호와 토큰 값은 남기지 않아요.
* 명령의 결과로 바뀐 상태는 `reply`와 별개로 **모든 연결에 `event`로** 퍼져요. 화면은 `reply`로
  "요청이 받아들여졌다"만 확인하고, 실제 값은 `event`로 그려요. 그래서 관리자 두 명이 동시에 보고 있어도
  화면이 어긋나지 않아요.
* 명령을 보낸 연결에는 그 명령이 일으킨 `event`가 `reply`보다 먼저 가요. `reply`를 받은 시점에 화면의 상태는
  이미 새 값이에요.
* 같은 `id`를 다시 보내면 서버는 실행하지 않고 처음 결과를 다시 보내요(연결이 끊겼다 붙었을 때 재전송 대비,
  연결마다 최근 64개 기억).
* 오류 코드: `forbidden`, `bad_request`, `not_found`, `conflict`, `unavailable`(서버가 종료 중), `internal`.

감사 기록의 `action`과 `target`은 다음과 같아요. 콘솔과 REST가 같은 값을 써요.

| 명령 | `action` | `target` |
|---|---|---|
| `repo.create`, `repo.update`, `repo.delete` | 명령 이름 그대로 | 저장소 이름. `repo.create`는 `저장소: 포맷 종류` |
| `repo.setActive` | `repo.disable`, `repo.enable` | 저장소 이름 |
| `assets.delete` | hosted는 `asset.delete`, proxy는 `cache.evict` | `저장소/경로` |
| `cache.invalidate` | `cache.invalidate` | `저장소/접두사` |
| `import.dir`, `import.archive` | 명령 이름 그대로 | `저장소: 폴더` 또는 `저장소: 파일 이름` |
| `jobs.cancel` | `job.cancel` | `작업이름 저장소` |
| `cleanup.run` | `cleanup.run` (주기 실행은 사용자 `system`) | 저장소 이름 |
| `gc.run` | `gc.run` (주기 실행은 사용자 `system`) | 빈 값, 미리보기는 `dry-run` |
| MCP `libraries.prefetch` | `cache.prefetch` | `저장소: N paths` |
| 업데이트 올리기, `update.apply`, `update.cancel` | `update.upload`, 지금은 `update.request`·예약은 `update.schedule`, `update.cancel` | `버전 (파일 이름)`, 버전 |
| 업데이트 결과(서버가 다시 시작할 때) | `update.applied`, `update.rolledBack`, `update.failed` (요청한 사용자) | `이전 → 새 버전: 메시지` |
| `bundle.export`, `bundle.import`, `bundle.delete` | 명령 이름 그대로. REST 올리기는 `bundle.upload` | `이름: 저장소들`, `파일 from 원본 서버 → 대상 저장소들`, 파일 이름 |
| `users.create`, `users.delete` | `user.create`, `user.delete` | `사용자: 역할`, 사용자 이름 |
| `users.update` | 역할은 `user.role`, 비밀번호는 `user.password`, 표시 이름·이메일은 `user.profile` | `사용자: 역할`, 사용자 이름, `사용자: 바뀐 칸` |
| 계정 화면과 `/api/account` (HTTP, [architecture.md](architecture.md) 4장) | `user.profile`, `user.password`, `user.password.reset`, `token.revokeAll`, 첫 관리자(`POST /api/setup`)는 `user.create` | `token.revokeAll`은 `사용자: 개수` |
| `perms.set`, `perms.revoke` | `perm.set`, `perm.revoke` | `사용자 / 저장소: 권한` 또는 `사용자 / 저장소` |
| `tokens.create`, `tokens.revoke`, `tokens.reveal` | `token.create`, `token.revoke`, `token.reveal` | `사용자 / 토큰 이름` (값은 남기지 않아요) |
| 콘솔 로그인, 로그아웃(HTTP) | `console.login`, `console.logout` | 클라이언트 주소, 빈 값 |

같은 동작의 REST 경로예요. 오류는 `{ "error": 메시지, "code": 오류 코드 }`예요.

| REST | 명령 |
|---|---|
| `POST /api/admin/repos`, `GET·PUT·DELETE /api/admin/repos/{name}` | `repo.create`, `repo.update`(본문은 `settings`, `?clearSecret=true`), `repo.delete`(`?detach=true`) |
| `PUT /api/admin/repos/{name}/active` | `repo.setActive` (본문 `{ "active": false }`, 응답은 저장소) |
| `DELETE /api/admin/repos/{name}/assets?path=` | `assets.delete` |
| `POST /api/admin/repos/{name}/invalidate?prefix=` | `cache.invalidate` (202 `{ jobId }`) |
| `POST /api/admin/repos/{name}/import` | 본문 `{ path, strip }`이면 `import.dir`, `{ uploadId, strip }`이면 `import.archive` |
| `GET /api/admin/jobs`, `GET·DELETE /api/admin/jobs/{id}` | `jobs` 목록, `jobs.cancel` |
| `POST /api/admin/repos/{name}/cleanup` | `?dryRun=true`면 `cleanup.preview`(200, 계획), 아니면 `cleanup.run`(202 `{ jobId }`). 본문을 주면 그 정책으로 |
| `POST /api/admin/gc` | `gc.run` (`?dryRun=true`, 202 `{ jobId }`) |
| `GET /metrics` | 명령 없음. Prometheus 지표([architecture.md](architecture.md) 10.4) |
| `GET /api/admin/bundles`, `DELETE /api/admin/bundles/{file}` | `bundle.list`, `bundle.delete` |
| `POST /api/admin/bundles/export`, `POST /api/admin/bundles/import` | `bundle.export`, `bundle.import` (본문은 명령 인자, 202 `{ jobId }`) |
| `GET·PUT /api/admin/bundles/{file}` | 번들 파트 내려받기, 올리기(201 `{ file, size }`, 같은 이름이 있으면 409) |
| `GET·POST /api/admin/users`, `PUT·DELETE /api/admin/users/{user}` | `users.*` |
| `PUT·DELETE /api/admin/users/{user}/permissions/{repo}` | `perms.set`(본문 `{ perm }`), `perms.revoke` |
| `GET·POST /api/admin/users/{user}/tokens`, `DELETE …/tokens/{id}` | `tokens.create`, `tokens.revoke` |
| `GET /api/admin/update`, `POST·DELETE /api/admin/update/apply` | `update.status`, `update.apply`, `update.cancel` (비밀번호로 로그인한 admin, 콘솔 세션이나 Basic) |
| `PUT /api/admin/update/packages/{file}` | 업데이트 패키지 올리기(201 `{ version, notes, newMigrations, file, uploadedAt }`, 거절은 400, [architecture.md](architecture.md) 14.5) |
| `GET /api/admin/audit?limit=&before=&user=&action=&target=&since=&until=` | `audit.query`와 같은 거르기(`action`은 여러 번). 응답은 배열 그대로 최신순 `[{ id, at, username, action, target }]`, `limit` 기본 100·최대 500, `before`는 이 `id`보다 앞선 기록 |

작업을 시작하는 REST 호출(`invalidate`, `import`, `bundles/export`, `bundles/import`, `cleanup`, `gc`)과 `GET /api/admin/jobs/{id}`에 `?wait=true`를 붙이면 작업이 끝날 때까지
(최대 10분) 기다렸다가 작업 상태를 돌려줘요. CI 스크립트가 따로 폴링하지 않아도 돼요.

### 4.5 닫힘 코드

| 코드 | 뜻 | 화면 동작 |
|---|---|---|
| `1001` | 서버 종료 | "서버가 멈췄어요" 표시, 다시 연결 시도 |
| `1008` | Pong이 45초 동안 없음 | 다시 연결 시도 |
| `1012` | 서버 재시작 | "서버가 다시 시작하는 중이에요" 표시, 다시 연결 시도 |
| `4401` | 로그아웃, 비밀번호·역할 변경, 사용자 삭제, 토큰 폐기 | 다시 연결하지 않고 로그인 화면으로 |
| `4403` | 권한 없음 | 다시 연결하지 않음 |
| `4409` | 프로토콜 버전 불일치 | "페이지를 새로 고쳐 주세요" |

서버가 보내는 코드는 `1001`, `1008`, `4401`이에요. 서버는 종료가 재시작인지 알 수 없어서 늘 `1001`로 닫아요.
`1012`, `4403`, `4409`는 화면이 알아듣는 코드예요(7.2). 권한이 없는 연결은 업그레이드 단계에서 HTTP 403으로 거절해요.

다시 연결은 1초에서 시작해 2배씩, 최대 30초, ±20% 지터를 줘요. 다시 붙으면 `subscribe`를 처음부터 보내고
snapshot으로 화면을 통째로 맞춰요. `since`로 이어받기는 하지 않아요(상태 주제는 snapshot이 작고,
`requests`는 손실을 허용하니 이어받을 이유가 없어요).

## 5. 서버 구현

```
goatgan-server/src/
├─ console/
│  ├─ mod.rs       라우트(/api/console/ws, /api/console/ticket), 업그레이드·인증·Origin 검사, 종료 때 연결 닫기
│  ├─ login.rs     POST /api/admin/login, logout, GET /api/admin/me, 세션 쿠키
│  ├─ conn.rs      연결 하나: hello, subscribe, snapshot, event, reply, resync, Ping/Pong
│  ├─ views.rs     주제별 snapshot. 원격 비밀번호, 토큰 값, 토큰 해시는 여기서 빼요
│  ├─ commands.rs  명령 실행. REST 핸들러와 같은 src/ops/ 함수를 불러요
│  └─ assets.rs    콘솔 화면 파일과 글꼴 (include_bytes!)
├─ events.rs       이벤트 허브(Events), 요청 기록, 저장소별 5분 지표
├─ ops/            관리 동작: 검증, 상태 바꾸기, 감사 기록, 이벤트 보내기
├─ admin_api.rs    관리 REST
├─ throttle.rs     로그인·Basic 인증 실패 제한기
├─ jobs.rs         작업 실행기
├─ importer.rs     폴더·zip·tar.gz 반입
└─ uploads.rs      반입할 업로드 보관
goatgan-server/console/   index.html, console.css, console.js, 글꼴
```

### 5.1 어디에 있나

| 기능 | 위치 |
|---|---|
| `GET /api/console/ws`, 서브프로토콜 검사, Origin 검사, 인증(티켓 `POST /api/console/ticket`, `Authorization` 헤더, 세션 쿠키) | `src/console/mod.rs` |
| 콘솔 로그인 `POST /api/admin/login`, `logout`, `GET /api/admin/me`, CSRF 검사 (3.1, 3.3절) | `src/console/login.rs`, 세션 테이블은 `migrations/0001_init.sql`의 `console_sessions` |
| 로그인과 Basic 인증 실패 스로틀링 (3.1절) | `src/throttle.rs`. 콘솔 로그인과 Basic이 같은 제한기(`Service::logins`)를 써요 |
| 클라이언트 주소 | `src/client_addr.rs`, 미들웨어 `client_scope`(`src/http.rs`) |
| `hello`, `subscribe`, `snapshot`, `event`, `reply`, `resync`, Ping/Pong | `src/console/conn.rs` |
| 주제 `service`, `network`, `repos`, `requests`, `users`, `tokens`, `audit` | `src/events.rs`, snapshot은 `src/console/views.rs` |
| 주제 `jobs` | `src/jobs.rs` |
| 명령 `network.*`, `assets.list`, `cache.count`, `negativeCache.clear` | `src/console/commands.rs` |
| 명령 `repo.*`, `assets.delete`, `users.*`, `perms.*`, `tokens.*` | `src/ops/` (`repos.rs`, `repo_active.rs`, `users.rs`) |
| 명령 `cache.invalidate`, `import.dir`, `import.archive`, `jobs.cancel` | `src/ops/imports.rs`, `src/importer.rs`, `src/jobs.rs` |
| `POST /api/admin/uploads`, `POST /api/admin/uploads/{id}/register`, `POST /api/admin/repos/{name}/upload/maven` | `src/admin_api.rs`, `src/uploads.rs`, `src/inspect.rs`, `src/ops/imports.rs` |
| 명령 `bundle.*`, `/api/admin/bundles…` | `src/bundle/`, `src/ops/bundles.rs`. 서버가 꺼져 있을 때는 `goatgan bundle export\|import` |
| 명령 `cleanup.preview`, `cleanup.run`, `gc.run`, `blobs.verify`, `/api/admin/repos/{name}/cleanup`, `/api/admin/gc` | `src/ops/cleanup.rs`, `src/cleanup_api.rs` |
| 명령 `server.*`, `/api/admin/server/endpoint`, `/api/admin/server/firewall` | `src/ops/server.rs`, `src/server_api.rs`, `src/endpoint.rs`, `src/host/firewall.rs` |
| 명령 `rules.reload`, `POST /api/admin/rules/reload`, Unix SIGHUP | `src/ops/rules.rs`. 성공하면 `repos`의 `upsert`와 감사 `rules.reload`를 보내요 |
| 명령 `audit.query`, `GET /api/admin/audit`의 거르기 (7.1절) | `src/ops/audit.rs`, `Db::audit_page`, 색인 `audit_log_username_id`(`migrations/0001_init.sql`) |
| 명령 `update.*`, `/api/admin/update…` | `src/ops/update.rs`, `src/update_api.rs`, `src/update/`, 교체는 `src/host/update.rs` |
| MCP `/mcp` ([architecture.md](architecture.md) 13장) | `src/mcp.rs` |
| OpenAPI 문서 `GET /api/openapi.json` (5.5절) | `src/openapi.rs`(utoipa), 검사는 `tests/openapi.rs` |
| API 보기 화면 `GET /api/docs` (5.5절, `api.docs`) | `src/api_docs.rs`, 스크립트는 `crates/goatgan-server/api-docs/`, 검사는 `tests/api_docs.rs` |
| 콘솔 화면 (2장, 5.4절) | `console/console.js`, `console/console.css`, `console/index.html` |
| 화면 파일과 글꼴 내장 (3.4절) | `src/console/assets.rs` |

### 5.2 이벤트와 연결

* 이벤트는 `src/events.rs`의 `Events` 하나로 모아요. 주제별 seq를 붙여 `broadcast` 채널(용량 4096) 하나로 보내고,
  연결은 구독한 주제만 걸러요. 따라잡지 못하면 `requests`는 `{ dropped }`로, 나머지 주제는 `resync`로 알려요.
* 저장소별 5분 지표는 30초 칸 10개짜리 고리로 세요. 요청 수와 상관없이 메모리가 일정해요.
  group을 거친 요청은 group과 실제로 답한 멤버 양쪽에 세요.
* `repos`의 `stats` 이벤트는 2초마다 지표를 모아 보내요. 요청마다 보내지 않아요. 만들기, 바꾸기, 지우기는
  명령을 처리한 곳에서 바로 `upsert`나 `delete`를 보내요.
* `audit`은 `audit_log`에 쓴 직후 보내요.
* **요청 계측**: `Service::get`이 결과 출처(`hit`/`fetch`/`stale`/`miss`)를 `Served`에 담아 돌려줘요.
  HTTP 미들웨어가 상태 코드·시간·바이트와 합쳐 `requests`로 보내요. group이면 `via`도 붙여요.
* **종료**: 종료가 시작되면 `service` 주제에 `draining`을 먼저 보내고, 진행 중 요청이 끝난 뒤 모든 연결을 `1001`로 닫아요.
  `service`의 `inflight`가 진행 중 요청 수예요. WebSocket 연결은 graceful shutdown의 "진행 중 요청"에 세지 않아요.
  세면 콘솔을 열어 둔 것만으로 종료가 30초 늦어져요.
* **연결 끊기**: 토큰 폐기, 역할·비밀번호 변경, 사용자 삭제, 로그아웃 때 해당 연결을 `4401`로 닫아요.
  비밀번호를 바꾸면 그 사용자의 세션도 지워요.
* **의존성**: WebSocket은 `axum`의 `ws` 기능을 써요.
* **정적 파일**: 콘솔 HTML/JS/CSS와 글꼴을 바이너리에 포함해요. 망분리 환경이라 CDN을 쓸 수 없어요.

### 5.3 관리 동작

* 관리 동작은 `src/ops/`에 모아요. 검증, 상태 바꾸기, 감사 기록, 이벤트 보내기를 한곳에서 해서 콘솔 명령과
  REST가 똑같이 움직여요. REST로 바꿔도 열려 있는 콘솔에 이벤트가 가요.
* 저장소는 실행 중에 하나씩 더하고 바꾸고 빼요(`Service::put_repo`, `remove_repo`). 이미 처리 중인 요청은
  바뀌기 전 정의로 끝나요. 저장소 만들기·바꾸기·지우기는 잠금 하나로 줄 세워서 이름 중복과 group 멤버 검사가 겹치지 않아요.
* 저장소를 지우면 파일, 네거티브 캐시, 권한을 함께 지우고, 다른 저장소가 쓰지 않는 블롭도 지워요.
* group 멤버는 같은 형식이어야 하고, 자기 자신이나 돌고 도는 구성(A가 B를, B가 A를 품는)은 안 돼요.
  group 안의 group은 허용해요.
* proxy는 `settings.proxy.url`이 http(s) 주소여야 해요. 종류에 맞지 않는 설정(hosted의 `proxy` 등)은 버리고 저장해요.
* 원격 비밀번호를 비워 보내면 사용자 이름이 같을 때 기존 비밀번호를 유지해요. 원격 토큰도 비우면 유지해요.
  둘 다 지우려면 `clearSecret: true`를 보내요. 원격 주소의 출처(scheme, 호스트, 포트)가 바뀌면 저장된 비밀번호와 토큰은
  따라가지 않아요. 새 주소에 필요하면 함께 보내요.
* 토큰 이름은 겹쳐도 돼요. `POST /api/admin/tokens`(자기 토큰 만들기)도 같은 함수를 써서 이벤트와 감사 기록이 남아요.
  감사 대상은 `사용자 / 이름`이에요.
* 마지막 admin은 역할을 빼거나 지울 수 없어요(`conflict`).
* 감사 기록 `network.mode`의 대상은 `online` 같은 모드 이름이에요. REST와 콘솔이 같은 값을 써요.
* 반입에서 룰이 다시 올리기를 막은 파일은 `skipped`로 세요. 룰에 맞지 않는 경로는 `failed`예요.
  같은 내용을 다시 반입하면 `imported`로 세요.
* 반입 중에는 포맷 훅(Maven 메타데이터 다시 만들기)을 건너뛰고, 끝난 뒤 아티팩트 폴더마다 한 번 돌려요.
  폴더째 지우기도 같아요.
* 서버가 멈추면 진행 중인 작업에 멈추라고 알려요. 이미 넣은 파일은 남아요.
* Maven 좌표 업로드는 multipart 폼이 아니라 쿼리와 본문으로 받아요. 콘솔이 XHR로 올리기 쉽고,
  multipart 파서 의존성이 늘지 않아요.

### 5.4 콘솔 화면

* 서버 오류 메시지는 다른 API처럼 영어예요. 콘솔은 `error.code`와 명령 이름으로 한국어 문구를 골라요(`console.js`의 `ERR_BY_COMMAND`).
  저장소 만들기·바꾸기의 `bad_request`만 어느 칸이 틀렸는지 메시지에서 알아봐요(이름, 원격 주소, group 멤버, 룰 덮어쓰기).
  HTTP 업로드는 상태 코드로 골라요(409는 "같은 릴리스가 이미 있어요" 등).
  업데이트 패키지 올리기는 400 응답 메시지 앞의 거절 코드(`bad_signature`, `not_newer` 등)로 골라요(`UPDATE_REFUSED`).
* `hello`의 `formats`는 서버가 아는 형식 목록이에요. 새 저장소 대화상자가 이 목록을 써요.
* 콘솔에서 "내 계정"으로 가거나 로그아웃해요. 원격 확인 주소는 콘솔이 모르니 설정 파일 항목을 안내해요.
  npm과 NuGet hosted는 "올리기" 탭 대신 클라이언트 설정 탭에 배포 명령을 보여줘요
  (파일을 그대로 PUT 해서 넣는 형식은 maven2와 raw예요). 실패한 작업은 빨간 점으로 보여요.
* 다시 연결을 시도할 때 업그레이드가 거절되면 브라우저는 이유(401/403)를 알려 주지 않아요. 그래서 붙지 못한 시도마다
  `GET /api/admin/me`로 로그인이 살아 있는지 보고, 끝났으면 로그인 화면으로 가요.
* Docker와 Cargo 저장소.
  * 새 저장소 대화상자의 기본 원격 주소는 Docker `https://registry-1.docker.io`, Cargo `https://index.crates.io/`예요(`DEFAULT_REMOTE`).
    종류를 바꾸면 공개 범위 기본값(hosted는 비공개, proxy·group은 공개)을 다시 맞춰요. 사용자가 직접 바꿨으면 그대로 둬요.
  * hosted도 "올리기" 탭이 없어요. npm·NuGet처럼 클라이언트로 배포해요. 만들고 나면 클라이언트 설정 탭으로 가요.
  * 클라이언트 설정: Docker는 `docker login`, `docker pull/push 호스트/저장소/이미지:태그`, Docker Hub proxy면 `library/`를 빼도 된다는 안내,
    콘솔을 HTTP로 열었으면 `insecure-registries`(podman은 `--tls-verify=false`). Cargo는 `.cargo/config.toml`의 `[registries.goatgan]`
    sparse 주소, proxy·group이면 `[source.crates-io] replace-with`, 인증이 필요하면 `global-credential-providers = ["cargo:token"]`과
    `cargo login --registry goatgan`, hosted면 `cargo publish --registry goatgan`.
  * Docker 저장소의 머리 주소는 `/repository/…` 대신 이미지 주소 앞부분(`host:port/저장소/`)을 보여줘요.
  * 파일 탭은 저장 경로를 그대로 폴더로 보여주되, `_tags` 폴더가 있는 곳(이미지 폴더)에서는 태그를 `이미지:태그`로 먼저 보여주고
    pull 명령을 복사하게 해요. `_blobs`, `_manifests`, `_taglist.json`은 "레이어와 config", "매니페스트", "태그 목록"으로 이름만 바꿔
    아래에 두고, 다이제스트 파일은 `sha256:앞 12자…`로 줄여요. 태그를 지우면 태그 파일만 지워지고 매니페스트와 레이어는 남는다고 알려줘요.
    이미지 목록을 한 번에 모으는 명령은 없어요. 이미지 이름이 여러 단계(`team/app`)라 폴더를 따라가는 편이 서버 명령을 늘리지 않아요.
  * Cargo 파일 탭은 저장 경로(`crates/…`, index 파일)를 그대로 보여줘요.
* PyPI, Go, Helm, MCP 서버 카탈로그 저장소.
  * 기본 원격 주소는 PyPI `https://pypi.org/simple/`, Go `https://proxy.golang.org/`예요. Helm은 기본값이 없어서 차트 저장소 주소를 적어요.
  * "올리기" 탭과 파일 등록 화면에 wheel·sdist, Go 모듈 zip, Helm 차트 tgz, MCP `server.json`을 놓으면 서버가 이름과 버전을
    읽어 알려 주고(`detected.type`이 `pypi`, `go`, `helm`, `mcp`), 같은 형식의 hosted 저장소만 고르게 해요. 등록은 `{ as: "pypi" }`,
    `{ as: "go" }`, `{ as: "helm" }`, `{ as: "mcp" }`예요. 이 형식의 저장소에는 다른 파일을 넣지 않아요.
  * MCP 서버 카탈로그(`mcp-registry`)는 skill처럼 새 저장소 대화상자에서 proxy를 고를 수 없어요.
  * 클라이언트 설정: PyPI는 `pip.conf`의 `index-url`(`…/simple/`), uv의 `[[tool.uv.index]]`, 비공개면 `__token__` 사용자와 토큰,
    hosted면 `~/.pypirc`와 `twine upload`. Go는 `GOPROXY`(끝의 `/` 없이)와 `GONOSUMDB`, 비공개면 `~/.netrc`, hosted면
    `git archive --prefix=<모듈>@<버전>/`로 만든 zip을 `<모듈>/@v/<버전>.zip`에 PUT 하는 명령. Helm은 `helm repo add`(비공개면
    `--username`·`--password`), hosted면 `curl --data-binary @차트.tgz …/api/charts`. MCP 서버 카탈로그는 레지스트리 API를 읽는
    `curl …/v0.1/servers?version=latest`, hosted면 `server.json`을 `servers/<이름>/<버전>/server.json`에 PUT 하는 명령.
* 공개 범위와 비활성.
  * 새 저장소 대화상자와 설정 탭에서 공개, 숨김, 비공개를 골라요. 목록의 줄에는 공개 범위를, 비활성이면 빨간 "비활성"을 보여줘요.
  * 설정 탭의 "저장소 상태"에서 비활성화해요. 바로 클라이언트가 실패하니 한 번 더 눌러요. 다시 켜는 버튼은 한 번이에요.
    "설정 저장"과 따로 `repo.setActive`를 보내요.
  * 비활성 저장소의 반입, 캐시 만료, 정리처럼 `conflict`로 거절되는 명령은 "비활성 저장소라서 하지 못했어요"로 알려줘요.
* 정리 정책과 블롭 GC.
  * 정책은 설정 탭이 아니라 저장소의 "정리" 탭에 따로 둬요. 정책 저장, 미리보기, 실행 결과가 한곳에 있어야 바꾼 정책을 바로
    미리 볼 수 있어서예요. 탭은 정리할 수 있는 저장소에만 나와요: proxy(쓰지 않은 기간, 최대 용량, maven2면 스냅숏),
    maven2 hosted(스냅숏만). 다른 hosted와 group은 둘 규칙이 없어서 탭이 없어요.
  * 주기 실행은 손으로만, 6·12·24시간, 일주일(`168h`), 직접 적기예요. 서버의 간격 형식에 일(`d`) 단위가 없어서 시간으로 적어요.
  * 저장은 `repo.update`예요. 이 명령은 설정을 통째로 바꾸니 지금 설정(공개 범위, 원격 주소와 계정, 룰 덮어쓰기, group 멤버)을
    그대로 담고 원격 비밀번호는 비워 보내요(서버가 기존 값을 지켜요). 설정 탭의 "설정 저장"도 `cleanup`을 그대로 담아
    보내서 정리 정책이 지워지지 않아요.
  * 미리보기는 언제나 지금 칸의 정책을 `policy`로 보내요. 저장하지 않은 정책이면 그렇다고 알리고, 정리하면 그 정책으로 한 번만 돌아요.
    미리 본 뒤 칸을 바꾸면 미리보기 결과를 버려요. 실행은 미리 본 정책을 그대로 `cleanup.run`에 넘겨요.
  * 주기 실행은 한 번도 돈 적이 없거나 간격이 지났으면 저장하자마자 돌아요(유지 관리 루프가 1초마다 봐요). 그래서
    `every`가 있는 정책을 저장할 때 감사 기록의 마지막 `cleanup.run`으로 지금 돌 차례인지 계산하고, 그렇다면 먼저 미리보기를 받아
    지울 파일이 있을 때 확인을 받아요. 감사 기록 스냅숏(300개)보다 오래전 실행이면 돌 차례로 봐요. 정리 탭에는 다음 주기 정리 시각도 보여요.
  * 실행 중에는 진행률과 "멈추기"를, 끝나면 마지막 정리 결과(정리한 파일, 규칙별 수, 그 사이 바뀌어서 남긴 파일)를 보여줘요.
    작업 목록은 메모리에만 있어서 서버를 다시 켜면 결과는 사라지고, 마지막 정리 시각은 감사 기록으로 계속 보여요.
  * 블롭 GC는 서버 전체 일이라 네트워크와 설정 화면에 둬요. "미리 보기"가 `gc.run { dryRun: true }` 작업을 시작하고, 끝나면 결과
    (훑어본 블롭, 참조 없는 블롭, DB가 모르는 파일, 오래된 임시 파일, 참조 수 고침, 남긴 새 파일, 없어진 내용과 경로)를 보여줘요.
    회수할 것이 있으면 "회수하기"가 나와요. `minAge`, `every` 같은 GC 설정은 콘솔이 몰라서 설정 파일 항목을 안내해요.
  * 작업 목록의 정리·GC 줄은 서버가 적은 영어 설명(`unused 90d`, `dry run`)을 한국어로 바꿔 보여주고, 누르면 정리 탭이나
    네트워크와 설정으로 가요. 감사 기록 `cleanup.run`, `gc.run`도 문장으로 보여요(분류는 "파일과 캐시").
  * 오류: `cleanup.*`와 `repo.update`의 `bad_request`는 메시지로 칸을 알아봐요(규칙 없음, hosted에 맞지 않는 규칙, 용량 형식,
    간격 형식, 너무 짧은 간격). `cleanup.run`·`gc.run`의 `conflict`는 "이미 돌고 있어요"예요.
* 망분리 번들은 반입 메뉴와 따로 메뉴를 둬요. 반입은 "망 밖 파일 묶음을 저장소 하나에 넣기"이고 번들은 서버 간 이송이라
  내보내기와 번들 폴더 파일 관리가 같이 있어야 해서예요. 번들 작업은 `jobs` 주제로 오니 반입 메뉴의 작업 목록에도 같이 보이고, 누르면 번들 메뉴로 가요.
  * 번들 폴더 목록은 주제가 아니라 `bundle.list` 명령으로 받아요. 메뉴를 열 때, 번들 작업이 끝날 때, 올리거나 지운 뒤 다시 받아요.
  * 내보내기 기간은 전체, 지난 번들 이후(이 서버가 기억하는 마지막 내보내기의 `createdAt`), 최근 7일, 30일, 날짜(브라우저 시간대의 자정)예요.
  * 내려받기는 `<a download>`로 `GET /api/admin/bundles/{file}`을 열어요. 세션 쿠키로 인증돼요. 결과에 파트마다 sha256을 보여주고 복사할 수 있어요.
  * 가져오기에서 파일을 고르면 파트마다 `PUT /api/admin/bundles/{file}`로 올린 뒤 `bundle.import { file }`을 보내요.
    번들 폴더에 같은 이름, 같은 크기의 파일이 있으면 다시 올리지 않아요. 저장소 대응은 `원본 = 대상` 줄로 적어요(`map`).
  * 번들 명령의 `bad_request`는 메시지에서 저장소 이름을 뽑아 한국어로 바꿔요(없는 저장소, 번들에 없는 저장소, group, 형식 불일치, 빠진 파트, 너무 작은 나누기 크기).

### 5.5 관리 REST 문서 (OpenAPI)

* `GET /api/openapi.json`이 OpenAPI 3.1 문서를 돌려줘요. 인증 없이 받을 수 있어요(API의 모양만 있고 서버의 데이터는 없어요).
  범위는 `/api/admin/*`(로그인, 로그아웃, `me` 포함), `/api/console/ticket`, 그리고 이 문서 자체예요.
  WebSocket `GET /api/console/ws`는 이 문서의 4장이 설명하므로 빼요. 저장소 내용(`/repository/...`, `/v2/...`)은
  포맷마다 클라이언트 프로토콜이라 넣지 않아요.
* 인증 방식 세 가지를 `securitySchemes`에 적어요. `basic`(사용자 이름과 비밀번호, 또는 비밀번호 자리에 토큰),
  `bearer`(`goatgan_` 토큰), `session`(쿠키 `goatgan_session`, GET/HEAD/OPTIONS가 아니면 `X-Requested-With: goatgan`도 필요).
  로그인과 문서는 인증이 없어도 되고, 티켓은 `Authorization` 헤더만 받아요.
* 오류 형식은 `ApiError` `{ error, code }`예요. `code`는 4.4 명령의 `error.code`와 같은 값이에요.
  인증 실패(401)와 권한 없음(403)은 일반 텍스트예요. 문서 생성기가 인증이 필요한 모든 동작에 401, 403을 붙여요.
* 토큰을 만들 때 응답의 `scopes`는 쉼표로 이은 문자열이에요(목록의 `scopes`는 배열). 문서도 그대로 적어요.
* **API 보기 화면 `GET /api/docs`**: 설정 `api.docs: true`일 때만 열려요(기본은 꺼짐, 꺼져 있으면 404).
  Scalar(`@scalar/api-reference`, MIT)가 이 문서를 읽어 보여 주고, 화면에서 요청을 보내 볼 수 있어요. 코드는 `src/api_docs.rs`예요.
  * 망분리 운영이라 CDN을 쓰지 않아요. Scalar의 standalone 스크립트를 gzip으로 압축해 `crates/goatgan-server/api-docs/`에
    버전을 붙인 이름으로 두고 바이너리에 넣어요(약 1.4 MB). gzip을 받는 클라이언트에는 그대로, 아니면 풀어서 보내요.
    버전을 바꿀 때는 같은 폴더의 `update.sh <버전>`을 돌리고 `src/api_docs.rs`의 버전을 고쳐요. 라이선스 원문도 같은 폴더에 있어요.
  * Scalar가 바깥에 닿는 기능은 모두 꺼요: 요청 프록시(지정하지 않음), 텔레메트리, AI 에이전트, MCP 생성기, Scalar 호스팅 클라이언트로 여는 버튼.
    CSP(`default-src 'self'; connect-src 'self'` …)가 그 밖의 바깥 요청도 막아요.
  * 화면에서 보내는 요청은 같은 출처로 가요. 콘솔 세션 쿠키가 함께 가도 관리 REST의 CSRF 검사(3.3)는 그대로라서, 변경 요청은
    화면의 인증란에 토큰이나 사용자 이름·비밀번호를 넣어 보내요.
  * 화면의 경로는 이 문서에 없어요. `tests/openapi.rs`의 `UNDOCUMENTED`에 이유와 함께 적혀 있어요.
* 관리 REST를 더하는 방법: 핸들러에 `#[utoipa::path(...)]`를 달고 `src/openapi.rs`의 `paths(...)`에 핸들러를 더해요.
  `json!`으로 만드는 응답은 `src/openapi.rs`에 모양을 적고, 요청 타입에는 `ToSchema`를 붙여요.
  `tests/openapi.rs`가 `src/`의 `.route("/api/...")`와 문서의 경로·메서드를 양쪽으로 비교하고, 실제 응답이 문서의 스키마에
  맞는지도 봐요. 문서에 없는 `/api/` 경로가 생기면 이 테스트가 실패해요.

## 6. 화면 원칙

* 바탕은 흰색과 아주 옅은 회색이에요. 강조색은 남색 `#4B4FD6` 하나예요. 주 버튼과 고른 줄에만 써요.
  나머지 색은 요청 결과 분류와 상태 점에만 써요.
* 글꼴은 Pretendard 하나예요. 경로, 주소, 코드만 Geist Mono예요. 두 글꼴 파일은 바이너리에 들어 있어요.
* 움직이는 것은 진행률 막대뿐이에요. 목록이 실시간으로 바뀌어도 줄이 미끄러지거나 깜빡이지 않아요.
* 버튼과 알림은 같은 동사를 써요. "만료시키기"를 누르면 "캐시 128개를 만료시켰어요"가 떠요.
* 실시간 이벤트로 패널을 다시 그려도 입력 중인 칸의 값, 커서, 스크롤 위치는 그대로예요.
* 키보드만으로 다 할 수 있어야 해요. 목록 줄은 Tab으로 옮겨 가고 Enter로 골라요. ⌘K로 어디든 가요.

## 7. 정한 것

* **콘솔은 `admin`만 써요.** `deployer`·`reader`는 열어 주지 않아요. 로그인은 403, WebSocket은 `admin only`예요.
  다른 역할이 하는 일(배포, 내려받기)은 빌드 도구와 REST로 충분해요. 콘솔 명령마다 역할 검사를 나눠 넣는 비용에 비해 얻는 게 적어요.

### 7.1 `audit.query`

`audit` 주제는 최근 300개만 보내요. 그보다 오래된 기록을 콘솔에서 보는 명령이에요(`src/ops/audit.rs`, 쿼리는 `Db::audit_page`).

| 명령 | `args` | `result` |
|---|---|---|
| `audit.query` | `{ before?, limit?, user?, actions?, target?, since?, until? }` | `{ entries: [{ id, at, username, action, target }], next }` |

* **페이지는 `id` 커서로 넘겨요.** `before`는 이 `id`보다 앞선 기록, `entries`는 최신순, `limit`은 기본 100·최대 500이에요.
  서버가 `limit + 1`개를 읽어 더 있으면 `next`에 마지막 `id`를, 없으면 `null`을 넣어요. 화면은 "더 보기"로 `before: next`를 보내요.
  시각이 아니라 `id`라서 같은 초의 기록이 빠지거나 겹치지 않아요. REST의 `before`와 같은 뜻이에요.
* **거르기는 서버에서 해요.** 화면의 분류 칩과 검색을 그대로 옮겨요. 300개만 받아 화면에서 거르면 오래된 기록을 못 찾아요.
  * `user`: 사용자 이름이 정확히 같은 것.
  * `actions`: `action` 접두사 목록(`["repo.", "asset.", "cache."]`). 화면의 분류(저장소, 파일과 캐시, 사용자와 토큰, 네트워크)는
    이 목록으로 바꿔 보내요. 분류표는 화면에만 있어서 분류를 고쳐도 서버는 그대로예요.
  * `target`: 대상에 들어 있는 글자(대소문자 구분 없음). `LIKE`의 `%`, `_`는 이스케이프해요.
  * `since`, `until`: `bundle.export`의 `since`와 같은 형식(Unix 초, `"2026-11-01"`, `"7d"`). `until`은 그 시각 앞까지예요.
    두 명령이 같은 함수(`ops::audit::time_arg`)로 읽어요. 형식이 틀리면 `bad_request`예요.
  * 빈 문자열과 빈 목록은 거르지 않는다는 뜻이에요. 조건은 모두 AND, `actions` 안은 OR예요.
  * `limit`이 500보다 크면 500으로 줄이고, 1보다 작으면 `bad_request`예요. 모르는 인자도 `bad_request`예요.
  * `target`의 대소문자 무시는 SQLite에서 `LIKE`라 ASCII만이고, 다른 DB에서는 `LOWER`·`ILIKE`라 DB가 아는 문자 모두예요. `actions` 접두사도 `LIKE`로 비교하고 이스케이프해요.
* **REST도 같은 거르기를 받아요.** `GET /api/admin/audit?user=&action=&target=&since=&until=`(`action`은 여러 번).
  응답은 배열이에요. 다음 페이지는 마지막 `id`를 `before`로 보내요.
  `limit`은 `audit.query`와 같아요. 기본 100이고 500보다 크면 500으로 줄이고, 1보다 작으면 400이에요. 숫자가 아닌 `limit`·`before`와 틀린 시각은 400이에요.
* 읽기 명령이라 감사 기록을 남기지 않아요. `assets.list`와 같아요.
* `audit_log`에는 `(username, id)` 색인(`audit_log_username_id`)이 있어요. `action` 접두사와 `id` 범위는 기본 키 순서로 읽어도 빨라요.
  `target` 부분 검색은 색인을 못 타지만, 한 번에 최대 500개를 찾으면 멈추고 `id` 범위로 좁혀지니 감사 기록이 수십만 줄이어도 충분해요.
* 화면: 감사 기록 목록 맨 아래에 "더 보기"를 둬요. 실시간 기록(위)과 지난 기록(아래)을 한 목록에 이어 붙이고 `id`로 중복을 지워요.
  분류나 검색을 바꾸면 지난 기록은 비우고 첫 페이지를 다시 받아요. 실시간 기록은 같은 조건으로 화면에서 걸러요.
  * 분류 칩(`AUDIT_GROUPS`)은 이름과 `action` 접두사 목록이에요. 네트워크 분류는 `network.`, `rules.`예요.
    어느 접두사에도 맞지 않는 동작은 "전체"에만 보여요.
  * 검색 칸은 아는 사용자 이름(`users` 주제)과 똑같으면 `user`로, 아니면 `target`으로 보내요. 서버 조건은 AND라 둘 중 하나만 골라요.
    지워진 사용자의 기록은 이름이 대상에 든 것만 찾아져요.
  * 첫 페이지는 `before`를 실시간 창(최대 2000개)의 가장 오래된 `id`로 보내요. 실시간 창과 겹치지 않아서 "더 보기"가 언제나 새 줄을
    보여줘요. 실시간 창이 2000개를 넘어 밀려난 기록은 지난 기록 맨 앞으로 옮기고, `audit` snapshot을 다시 받으면 지난 기록을 비워요.
  * 검색 칸에 치는 동안에는 250ms 기다렸다가 한 번만 보내요. 실패하면 "다시 받기"가 나와요.

### 7.2 아직 없는 것

* 서버는 닫힘 코드 `1012`(재시작), `4403`(권한 없음), `4409`(프로토콜 버전 불일치)를 보내지 않아요. 화면만 이 코드를 알아들어요(4.5).
* 연결마다 송신 큐 길이를 따로 제한하지 않아요. 지금은 `Events`의 `broadcast` 용량(4096)이 한도예요(5.2).
