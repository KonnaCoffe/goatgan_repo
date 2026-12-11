# Goatgan Repo 설계

Goatgan Repo는 Rust로 만든 설치형 아티팩트 저장소예요. 바이너리 하나로 Maven, npm, NuGet, Docker/OCI, Cargo, Raw를
hosted·proxy·group 저장소로 제공하고, 외부망이 끊긴 곳에서도 오프라인 모드와 망분리 번들로 운영해요.
이 문서는 지금 서버가 어떻게 되어 있는지 설명해요. 관리 콘솔의 WebSocket 프로토콜은 [control-ui.md](control-ui.md)에 있어요.

## 목차

1. [개요](#1-개요)
2. [크레이트 구조](#2-크레이트-구조)
3. [요청 흐름](#3-요청-흐름)
4. [계정](#4-계정)
5. [프로젝트, 검색, 배지, 둘러보기](#5-프로젝트-검색-배지-둘러보기)
6. [화면 언어](#6-화면-언어)
7. [데이터 모델과 DB](#7-데이터-모델과-db)
8. [OS 서비스와 배포 패키지](#8-os-서비스와-배포-패키지)
9. [망분리 이송 번들](#9-망분리-이송-번들)
10. [정리 정책, 블롭 GC, 지표](#10-정리-정책-블롭-gc-지표)
11. [세부 동작](#11-세부-동작)
12. [범위 밖과 앞으로 할 일](#12-범위-밖과-앞으로-할-일)
13. [MCP와 에이전트](#13-mcp와-에이전트)
14. [자체 업데이트](#14-자체-업데이트)

## 1. 개요

Goatgan Repo는 Rust로 만든 아티팩트 저장소예요. hosted·proxy·group 저장소, 네트워크 모드에 따른 캐시 제공,
오프라인 반입을 기본으로 하고, 스토리지 추상화(로컬, S3), 스코프 토큰, 여러 포맷의 호스팅을 함께 제공해요.

| 영역 | 결정 | 이유/메모 |
|---|---|---|
| 언어/HTTP | **Rust, Axum, SQLx** | |
| DB | **SQLite** | 서버 바이너리 안에 들어 있어 따로 띄울 DB가 없어요 (7장) |
| 배포 | **바이너리 하나** | OS 서비스 등록과 deb·rpm·msi 패키지는 8장 |
| 블롭 저장소 | **`BlobStore` trait**: 로컬, S3 호환 저장소 중 설정으로 선택 | sha256 주소 (2.1) |
| 저장소 종류 | **hosted / proxy / group 전 포맷** | |
| 포맷 정의 | **YAML 룰셋 + Rust `Format` trait** | 룰셋은 `formats/*.yaml`, 바이너리에 포함 |
| 그룹 메타데이터 | **병합** (`Format::merge`) | maven-metadata, packument, NuGet, Cargo index, OCI 태그 목록 |
| 네트워크 모드 | **online / offline / auto** | 오프라인일 때 캐시만 제공, stale 허용 |
| 오프라인 반입 | **콘솔 업로드, zip/tar.gz, 서버 폴더** | 작업으로 실행하고 진행률을 콘솔에 표시 |
| 인증 | **역할 + 스코프 토큰** | 토큰 권한 = min(소유자, 스코프), 실패 로그인 스로틀링 (3.7) |
| API 문서 | **utoipa**, `GET /api/openapi.json` | 보기 화면 `/api/docs`(Scalar, 기본 꺼짐) |
| 포맷 | **Maven(`maven2`), npm, NuGet, Raw, Cargo, Docker/OCI** | 6개 포맷 모두 hosted·proxy·group |

## 2. 크레이트 구조

```
goatgan/
├─ crates/
│  ├─ goatgan-rules     YAML 룰셋 엔진 (first-match, TTL, redeploy, merge 이름)
│  ├─ goatgan-storage   BlobStore trait + 로컬 파일 시스템(원자적 rename), S3 호환 저장소 구현 (sha256 주소)
│  ├─ goatgan-formats   Format trait + maven2, npm, raw, nuget, cargo, docker
│  └─ goatgan-server    설정, SQLite 메타데이터, 저장소 서비스, 인증, Axum 라우터, `goatgan` 바이너리
├─ formats/           내장 룰셋 YAML (바이너리에 include_str!로 포함)
├─ configs/           예시 설정
└─ docs/
```

의존 방향: `server → formats → rules`, `server → storage`. 포맷은 DB와 HTTP를 모르고,
`RepoAccess` trait로만 저장소를 읽고 써요.

### 2.1 블롭 저장소

서버는 `BlobStore` trait만 알아요. `storages`에 이름 붙은 storage를 여러 개 두고, 저장소마다 하나를 골라요.
`type`으로 구현을 고르고 기본값은 `local`이에요. `storages`를 적지 않으면 로컬 디스크(`data.dir/blobs`)의 `default` 하나예요.

```yaml
storages:
  default:                                   # 꼭 있어야 하는 이름. storage를 고르지 않은 저장소가 써요
    type: s3                                 # local (기본) | s3
    s3:
      endpoint: "http://minio.internal:9000"   # 비우면 AWS S3
      bucket: goatgan
      region: us-east-1                        # 비우면 AWS_REGION, 그것도 없으면 us-east-1
      prefix: blobs                            # 버킷 안 키 접두사
      pathStyle: true                          # 생략하면 endpoint가 있을 때 true, AWS면 false
      accessKeyId: goatgan                     # 비우면 AWS_ACCESS_KEY_ID
      secretAccessKey: "..."                   # 비우면 AWS_SECRET_ACCESS_KEY
      sessionToken: ""                         # 비우면 AWS_SESSION_TOKEN
  archive:
    type: local
    path: /mnt/archive/goatgan               # 생략하면 default는 data.dir/blobs, 다른 이름은 data.dir/storages/<이름>
    fsync: batch                             # local에서만 의미가 있어요
repositories:
  - { name: releases, format: maven2, kind: hosted, storage: archive }
```

* **저장소와 storage**: 저장소는 만들 때 storage를 하나 골라요(설정의 `storage:`, REST·콘솔 `repo.create`의 `storage`,
  없으면 `default`). 그 뒤에는 바꿀 수 없어요. group은 파일이 없어서 storage를 받지 않고, 멤버마다 그 멤버의 storage에서 읽어요.
  코드는 `Service::stores`(`src/service/stores.rs`)에서 `blobs_of(repo)`로 꺼내 써요.
* **중복 제거는 storage 안에서**: `blobs` 행의 키가 `(storage, sha256)`이에요. 같은 내용이 두 storage에 있으면 행도 내용도
  둘이에요. 참조 수는 그 storage를 쓰는 저장소의 자산만 세요. OCI cross-mount는 같은 storage 사이에서만 링크하고, 다르면
  클라이언트가 내용을 올려요.
* **시작할 때 검사**: `default`가 없거나, 두 storage가 같은 폴더(경로는 구성 요소로 비교)나 같은 버킷 접두사를 가리키거나
  (서로의 블롭을 GC가 모르는 내용으로 보고 지워요), DB의 저장소가 설정에 없는 storage를 쓰면 서버가 뜨지 않아요.
  storage 이름은 저장소 이름과 같은 규칙(영문자, 숫자, `.`, `_`, `-`)이에요.
* storage를 옮기는 기능(복사 → 검증 → 전환)은 없어요. 아래 키 배치대로 내용을 복사하고 DB의 `repositories.storage`와 `blobs.storage`를
  바꾸면 돼요.

* **키 배치**: 두 구현 모두 `<ab>/<cd>/<sha256>`이에요. S3는 앞에 `prefix/`가 붙어요. 그래서 로컬에서 S3로
  옮길 때는 `data.dir/blobs/` 아래를 `tmp/`만 빼고 버킷의 `prefix/` 아래로 그대로 복사하면 돼요(DB는 그대로).
* **스풀 폴더**: 업로드 본문, 반입 파일, 콘솔 업로드는 블롭 저장소와 따로 `data.dir/tmp`에 써요.
  해시를 다 계산한 뒤 `BlobStore::put_file`로 넘겨요. 로컬은 rename이고, 스풀 폴더가 다른 파일 시스템이면
  저장소 안 임시 파일로 복사한 뒤 rename해요. 어느 쪽이든 읽는 쪽에는 완성된 블롭만 보여요.
  S3는 PUT 또는 멀티파트 완료 요청이 끝나야 객체가 생겨서 반쪽 객체가 보이지 않아요.
* **S3 업로드·읽기**: 16 MiB 이하는 PUT 한 번, 더 크면 16 MiB 파트로 멀티파트 업로드를 해요(동시 8개).
  실패하면 멀티파트를 중단(abort)해요. 같은 sha256이 이미 있으면 올리지 않아요(HEAD로 확인).
  읽기는 GET 응답을 스트림 그대로 `AsyncRead`로 넘겨서 메모리에 다 올리지 않아요.
* **자격 증명**: 설정 값이 우선이고, 비어 있으면 `AWS_*` 환경 변수를 봐요. 둘 다 없으면 `object_store`가
  EC2 인스턴스 메타데이터(169.254.169.254)를 시도해요. 망분리 사이트에서는 키를 꼭 지정해요.
  `default`의 종류는 `GOATGAN_STORAGE_TYPE`(local | s3), fsync는 `GOATGAN_FSYNC`로도 바꿀 수 있어요.
* **크레이트 선택**: `object_store` 0.14(Apache Arrow 프로젝트)의 `aws` 기능을 써요. 아래는 reqwest 0.13
  (rustls) + tokio만 쓰는 바이너리에 각 크레이트를 붙여 macOS arm64 release(strip)로 잰 값이에요.

  | 크레이트 | 바이너리 증가 | 의존 크레이트 증가 | TLS·HTTP 스택 |
  |---|---|---|---|
  | `object_store` 0.14 (`aws`) | +0.9 MB | +45 | 이미 쓰는 reqwest 0.13, rustls 0.23, aws-lc-rs를 공유 |
  | `rust-s3` 0.38 (`tokio-rustls-tls`) | +2.6 MB | +53 | reqwest 0.12와 ring을 따로 끌어옴 |
  | `aws-sdk-s3` 1.161 + `aws-config` | +9.3 MB | +109 | hyper 0.14, rustls 0.21을 따로 끌어옴(기본 기능) |

  `object_store`는 Windows(`x86_64-pc-windows-gnu`)로도 그대로 빌드돼요. aws-lc-rs는 reqwest 때문에 이미
  빌드하고 있어서 새 툴체인 요구가 없어요. 멀티파트(`BufWriter`), 재시도, 서명을 직접 구현하지 않아도 되고,
  테스트에서는 같은 trait의 메모리 구현(`InMemory`)으로 저장 로직을 확인해요.
* **테스트**: `tests/storages.rs`가 storage 둘로 저장, 중복 제거, group 읽기, 저장소 삭제, GC, 검증, 시작 검사를 확인해요.
  `goatgan-storage`의 단위 테스트는 메모리 구현으로 키 배치, 중복 제거, 멀티파트 경로를 확인해요.
  실제 서버 테스트(`goatgan-storage/tests/s3_live.rs`, `goatgan-server/tests/s3.rs`)는 `GOATGAN_TEST_S3_ENDPOINT`가
  있을 때만 돌아요(`GOATGAN_TEST_S3_ACCESS_KEY`, `GOATGAN_TEST_S3_SECRET_KEY`, 버킷은 `GOATGAN_TEST_S3_BUCKET`,
  기본 `goatgan-test`, 미리 만들어 둬요). 확인한 환경: podman으로 띄운 rustfs(MinIO 호환)에서 40 MiB 멀티파트 업로드,
  스트리밍 읽기, Maven 배포·다운로드·삭제.

## 3. 요청 흐름

### 3.1 일반 흐름

```
GET /repository/{repo}/{path}
  └─ 비활성 저장소면 403 (3.4)
  └─ 인증(공개·숨김은 익명 읽기, Basic: 비밀번호 또는 goatgan_ 토큰)
  └─ Service::get(repo, path)
       ├─ hosted: assets 조회 → 블롭, 없으면 Format::synthesize (체크섬 등)
       ├─ proxy : 캐시 신선 → 제공
       │          만료/없음 → 네트워크 모드 확인 → 원격 조회
       │              200 → 블롭 저장, TTL 기록   304 → 만료 연장
       │              404 → 네거티브 캐시        오류 → serveStaleOnError면 stale 제공
       └─ group : 멤버를 순서대로 조회
                  룰의 merge가 비어 있으면 첫 히트, 있으면 Format::merge로 병합
                  hosted 멤버에 그 패키지가 있으면 뒤의 proxy 멤버는 묻지 않아요
PUT /repository/{repo}/{path}   (hosted만, write 권한)
  └─ 임시 파일에 스풀하며 sha256 → Format::validate_upload → 저장소별 락
     → redeploy 규칙 확인 → 블롭 저장 → assets upsert → Format::on_changed (메타데이터 재생성)
```

**group의 hosted 우선**: 앞순위 hosted 멤버(중첩 group 안의 것 포함)가 가진 패키지는 뒤의 proxy 멤버에서 버전도 파일도
받지 않아요. 공개 레지스트리에 같은 이름으로 올린 패키지가 내부 패키지를 대신하지 못해요. 패키지는 `Format::package_of`로
정해요(maven2 `groupId:artifactId`, npm·NuGet·Cargo 패키지 이름, Docker 이미지, skill 이름). raw는 패키지가 없어 첫 히트 그대로예요.
공개 패키지를 고쳐 hosted에 올리면 그 이름의 공개 버전은 group에서 보이지 않아요. 둘 다 필요하면 이름을 바꿔 올려요.
proxy를 hosted보다 앞에 두면 이 규칙은 적용되지 않아요. 비활성 hosted 멤버가 가진 패키지도 뒤의 proxy 멤버에서 받지
않아요(3.4). Docker referrers 목록도 같아요.

**upstream 요청**: 리다이렉트는 10번까지 따라가요. https에서 http로 내려가는 리다이렉트와, upstream이 이 서버
(`localhost`, loopback)나 link-local 주소(클라우드 메타데이터 `169.254.169.254` 등)에 있지 않은데 그 주소로 가는 리다이렉트는
따르지 않고 실패로 봐요. 출처가 바뀌는 리다이렉트에는 원격 비밀번호·토큰을 보내지 않아요. 검색 결과, 레지스트리 토큰,
Cargo `config.json`처럼 통째로 읽는 응답은 16 MiB까지만 받아요. upstream 실패의 자세한 내용(주소, 원인)은 서버 로그에만
남기고, 클라이언트에는 `502 upstream unavailable`만 보내요. 경로가 공백으로 끝나면 404예요. MySQL·MariaDB·SQL Server는
끝 공백을 무시하고 비교해서, 그 경로의 네거티브 캐시가 진짜 경로를 가리게 되기 때문이에요. 네거티브 캐시는 새 404를 기억할
때 그 저장소의 만료된 항목을 지워요.

**프로토콜 엔드포인트가 있는 포맷**(NuGet, npm, Cargo)은 `Format::intercepts()`가 참이에요. 이때 서버는 경로 끝의 `/` 하나를 떼고
(`dotnet`이 붙여 보내요), 인증 뒤 `Format::intercept`에 먼저 물어봐요. hosted 쓰기 요청은 본문을 임시 파일로
받은 다음 저장소 락 안에서 넘겨요. 포맷이 처리하지 않으면 위의 일반 흐름으로 가고, 읽기는 `Format::asset_path`로
요청 경로를 저장 경로로 바꿔요(`v3/flatcontainer/Foo/...` → `foo/...`). `Format::public_path`가 참인 경로
(NuGet 서비스 인덱스)는 로그인 없이 읽을 수 있어요. 이 메서드들은 모두 기본 구현이 있는 trait 메서드예요.
NuGet은 `X-NuGet-ApiKey` 헤더의 `goatgan_` 토큰으로도 인증해요.

`/repository/`와 `/v2/` 아래의 응답에는 `Content-Security-Policy: sandbox`와 `X-Content-Type-Options: nosniff`를 붙여요.
업로드 때 내용을 검사하는 파일(`.pom`, Docker manifest·tag)은 메모리에 읽어서 16 MiB를 넘으면 400이에요.

저장된 파일은 콘솔과 같은 출처라서, 브라우저가 열어도 로그인한 사람의 세션으로 스크립트가 돌지 않게 해요. 스스로 정책을
정하는 서버 페이지는 그 값을 지켜요.

### 3.2 npm

npm은 여기에 세 메서드를 더 써요(역시 기본 구현이 있어요).

| 메서드 | 하는 일 | npm에서 |
|---|---|---|
| `intercept` | publish, deprecate, unpublish, dist-tags, `-/ping`, `-/whoami` | 나머지 GET은 일반 흐름으로 |
| `asset_path` / `upstream_path` | 요청 경로 ↔ 저장 경로 ↔ upstream 경로 | `GET /left-pad` → `left-pad/packument.json` → upstream `/left-pad` |
| `adopts` / `adopt` | upstream 문서를 캐시하기 전에 고침. 저장본이 upstream 주소를 몰라도 되게 해요 | 쓰지 않아요 (PyPI가 써요, 3.9) |
| `rewrites` / `rewrite` | 저장된 문서를 제공할 때 이 서버에 맞게 고침 (ETag는 바뀐 바이트 기준) | packument의 `dist.tarball`을 `{요청 주소}/repository/{repo}/{pkg}/-/{file}`로 |
| `listed_files` / `prune` | 문서가 가리키는 파일 중 이 저장소에 없는 것을 문서에서 뺌 (아래 "줄이기") | tarball이 없는 버전을 `versions`·`time`·`dist-tags`에서 빼요 |

* `%2f`로 인코딩된 스코프 이름(`@acme%2fui`)은 Axum이 경로를 디코딩해서 `@acme/ui`와 같아요.
* publish 본문은 첨부 tarball을 base64로 담은 JSON 하나예요. 통째로 파싱하지 않고 스트리밍으로 훑어
  첨부 위치만 기록한 뒤(`npm/scan.rs`), tarball을 파일에서 바로 디코딩하며 sha1·sha512를 계산해
  `dist.shasum`·`dist.integrity`를 서버가 채워요. 클라이언트가 보낸 `dist`는 믿지 않아요.
  본문에서 첨부를 뺀 부분은 64 MiB, 객체·배열은 128겹까지예요(400).
* hosted에 저장하는 packument는 16 MiB까지예요. publish, deprecate, dist-tag 변경으로 이보다 커지면 `413`이고
  아무것도 바꾸지 않아요. 문서를 제공하거나 검색할 때 전체를 파싱해서 메모리를 크기의 몇 배 쓰니까 크기를 묶어 둬요.
* 실패한 publish는 이미 저장한 tarball을 지워 아무것도 남기지 않아요. 버전은 덮어쓸 수 없어요(403).
* **줄이기**: hosted는 항상, proxy는 오프라인일 때만 packument를 저장소에 있는 tarball에 맞춰 줄여서 제공해요.
  tarball 파일 이름(`dist.tarball`의 마지막 부분, 없으면 `{이름}-{버전}.tgz`)이 `{pkg}/-/`에 없는 버전과 그 `time`,
  그 버전을 가리키는 dist-tag를 빼요. `latest`가 빠지면 남은 버전 중 가장 높은 정식 버전(없으면 가장 높은 버전)으로 정해요.
  저장된 문서는 그대로 두고 응답만 바꿔요(이유는 9.3). group은 멤버가 줄인 문서를 병합해요.
  온라인 proxy는 없는 tarball을 upstream에서 받으면 되니까 줄이지 않아요.
* **문서 캐시**: 줄인 문서, 주소를 바꾼 문서, group 병합 문서를 메모리 LRU(`service/docs.rs`, 64 MiB, 한 문서가
  16 MiB를 넘으면 넣지 않음)에 둬요. 키는 원본 내용의 sha256에 결과를 바꾸는 값을 붙여요.
  줄이기는 `{포맷}|{원본 sha256}|{tarball 이름 목록의 해시}`, 주소 바꾸기는 `{저장소}|{요청 주소}|{원본 sha256}`,
  병합은 `{group}|{경로}|{멤버 응답 sha256 목록}`이에요. 내용이 바뀌면 키가 바뀌어서 낡은 항목을 줄 일이 없고,
  지우는 규칙은 오래 안 쓴 것부터예요. 줄이기는 요청마다 tarball 목록을 DB에서 한 번 읽어요(인덱스 범위 조회).
  문서를 만드는 일(파싱·직렬화)은 `spawn_blocking`에서 해요.

**`npm login`**. 어느 npm 저장소(hosted·proxy·group) 주소로 해도 되고, 두 방식 모두 비밀번호를 `auth::password_login`으로
확인해서 실패 스로틀링(콘솔·Basic과 같은 `Service::logins`)이 걸려요. 성공하면 이름이 `npm login`이고 스코프가 `read,write`,
만료 없는 `goatgan_` 토큰을 새로 만들어요(감사 기록 `token.create`). admin이 아닌 사용자도 받아요. 콘솔은 그대로 admin 전용이에요.
`.npmrc`에 `_authToken`이나 `_auth`를 직접 써도 돼요.

* 예전 방식 `PUT -/user/org.couchdb.user:{name}`: 본문의 `name`·`password`를 확인하고 `201 {ok, id, token}`.
  틀린 비밀번호와 없는 사용자는 똑같이 `401 {error}`, 스로틀링은 `429` + `Retry-After`. 사용자를 새로 만들지는 않아요(adduser 없음).
* 브라우저 방식(npm 9+의 기본) `POST -/v1/login` → `{loginUrl, doneUrl}`. `loginUrl`은 `{baseUrl}/npm/login/{id}`의
  작은 로그인 화면(`src/npm_login.html`, 콘솔과 별개)이고, 화면이 사용자 이름·비밀번호를 `X-Requested-With: goatgan`을 붙여 같은 주소로 POST해요.
  npm은 `doneUrl`(`{baseUrl}/repository/{repo}/-/v1/done/{id}`)을 인증 없이 폴링해서, 끝나기 전에는 `202 {}` + `Retry-After: 2`,
  끝나면 `200 {token}`을 한 번 받아요. 대기 중인 로그인은 메모리에 15분 있어요. 모두 1000개, 시작한 클라이언트 주소마다 10개까지이고
  넘으면 `429`라서 npm이 예전 방식으로 넘어가요. 두 주소의 id가 서로 달라서
  브라우저 주소(기록, 화면)로는 토큰을 받을 수 없고, 화면에 시작한 클라이언트 주소와 시각을 보여 줘요(남이 보낸 링크로 로그인하는 피싱 대비).
  콘솔이 admin 전용이라 이미 로그인한 세션으로 승인하지 않고 화면에서 비밀번호를 받아요.
* 브라우저 방식에는 `server.baseUrl` 설정이 있어야 해요(비우면 쓰는 `http://localhost:<port>` 추정값은 안 쳐요).
  없으면 `POST -/v1/login`이 `404`라서 npm이 터미널에서 사용자 이름·비밀번호를 묻는 예전 방식으로 넘어가요.
* `-/user/…`, `-/v1/login`, `-/v1/done/…`, `-/v1/search` 아래 경로라도 npm이 아닌 저장소(raw 등)에서는 일반 흐름으로 가요.
* 로그인 경로는 npm이 자격 증명 없이 부르니 비공개 저장소에서도 익명으로 답해요. 그래서 그 이름의 npm 저장소가 있는지는
  익명에게도 드러나요(3.4 "없는 저장소").

**`npm search`** (`GET -/v1/search?text=&size=&from=`). 읽기 권한은 일반 GET과 같아요. `size`는 기본 20, 1~250, `from`은 0~10000이고
잘못된 값은 기본값으로 읽어요. `text`는 1024바이트까지이고 더 길면 `400 {error}`예요.
응답은 공개 레지스트리 모양(`objects[].package`, `score`, `searchScore`, `total`, `time`)이고,
`package.maintainers`는 항상 배열이에요.

* hosted: 저장된 packument를 읽어 이름·설명·키워드에 대소문자 없이 부분 일치하는 것을 찾아요. 검색어의 단어는 모두 맞아야 하고,
  `keywords:a,b`(그중 하나), `scope:x`도 받아요. 다른 한정자(`author:`, `is:` 등)는 무시해요. 이름이 검색어와 같은 것, 이름에 들어 있는 것,
  나머지 순서예요. 점수는 고정값(1)이에요. 버전·설명·키워드·날짜는 `latest` 버전에서, `publisher`는 그 버전의 `_npmUser`에서 가져와요.
  검색으로 읽은 문서는 다운로드로 세지 않아요(정리 정책의 마지막 접근 시각을 바꾸지 않아요). 저장된 문서를 그대로 읽고 줄이지 않아요.
  파싱과 정렬은 `spawn_blocking`에서 해요.
* proxy: 온라인이면 upstream의 `-/v1/search`에 `text`와 `size = from + size`를 넘겨 그 결과를 써요. 오프라인이거나 upstream이
  실패하면 캐시된 packument를 hosted와 같은 방법으로 찾아요.
* group: 멤버 순서대로 결과를 모으고 같은 이름은 먼저 나온 멤버 것만 남겨요. `total`은 멤버 `total`의 합에서 겹친 수를 뺀 값이에요.
  호출자의 목록에 안 나오는 저장소(3.4: 익명은 공개만)는 건너뛰어요. 그래서 공개 group이라도 멤버가
  숨김이나 비공개면 익명 검색 결과에 안 나와요(일반 GET은 group 권한만 봐요).

확인한 클라이언트: npm 11.19.1로 두 로그인 방식 모두, 로그인 뒤 `publish`·`install`, group 주소의 `npm search`에서
hosted와 registry.npmjs.org proxy 결과가 함께 나오는 것.

### 3.3 Cargo

Cargo는 sparse index 방식만 지원해요(`formats/cargo.yaml`, `goatgan-formats/src/cargo.rs`).

| 요청 경로 (`/repository/{repo}/` 아래) | 처리 |
|---|---|
| `config.json` | 포맷이 만들어요. `dl` = `…/api/v1/crates`, `api` = 저장소 주소. proxy·group도 upstream 것 대신 이 서버 주소를 줘요 |
| `1/a`, `2/ab`, `3/a/abc`, `ab/cd/abcd` | index 파일(버전마다 JSON 한 줄). 일반 흐름: hosted는 저장본, proxy는 TTL 10분 캐시, group은 `cargo-index` 병합 |
| `api/v1/crates/{name}/{version}/download` | `asset_path`가 `crates/{name}/{name}-{version}.crate`로 바꿔 일반 흐름으로. proxy는 영구 캐시 |
| `PUT api/v1/crates/new` | `cargo publish`. hosted만 받아요 |
| `DELETE …/{name}/{version}/yank`, `PUT …/unyank` | index 줄의 `yanked`를 바꿔요 |
| `GET api/v1/crates?q=&per_page=` | `cargo search`. 서버(`src/service/cargo.rs`)가 답해요. 아래 참고 |
| `GET`·`PUT`·`DELETE api/v1/crates/{name}/owners` | `cargo owner --list/--add/--remove`. hosted만, 아래 참고 |

* publish 본문(`u32 LE` 길이 + 메타데이터 JSON + `u32 LE` 길이 + `.crate`)을 임시 파일에서 읽으며
  `.crate`의 sha256을 계산해 `cksum`으로 써요. index 줄은 서버가 만들어요(`explicit_name_in_toml`은 `name`/`package`로,
  `dep:`·`?/`를 쓰는 기능은 `features2`와 `v: 2`로, `pubtime` 추가). `.crate`를 먼저 저장하고 index를 실패하면 지워요.
* 같은 버전(빌드 메타데이터만 다른 것 포함)과 대소문자만 다른 이름은 409로 막아요.
  일반 `DELETE`로 `.crate`를 지우면 `on_changed`가 그 버전 줄을 index에서 빼요.
* hosted는 레지스트리 API로만 써요. 그 밖의 경로에 `PUT`하면 405이고, 일반 `DELETE`는 `admin`(토큰이면 `admin` 스코프도)만 해요.
  index 파일이나 `.crate`를 직접 쓰면 소유자 확인을 지나치기 때문이에요. 메타데이터를 읽지 못하는 publish는 400이에요.
* 인증: `cargo login` 토큰은 `Authorization` 헤더에 스킴 없이 들어와서, `goatgan_`로 시작하면 Bearer처럼 받아요.
  Cargo는 `config.json`을 먼저 익명으로 받고 401이면 토큰을 붙여 다시 요청해요. 그래서 `auth-required`는
  "이 요청이 인증되었는가"로 정해요. 비공개 저장소에서만 참이 돼요. Cargo 쪽은 인증 레지스트리에
  `[registry] global-credential-providers = ["cargo:token"]` 설정이 필요해요.
* proxy upstream은 원격 sparse index 주소예요(`https://index.crates.io/`). 다운로드는 다른 호스트에 있어서
  `Format::upstream_base`(기본 구현 있음)로 정해요. `index.crates.io`면 `https://static.crates.io/crates/{name}/{version}/download`,
  그 밖의 upstream은 `{upstream}/api/v1/crates/{name}/{version}/download`(이 서버의 hosted와 같은 모양)에서 받아요.
  upstream의 `config.json`을 읽어 `dl`을 따르지는 않아요.
* group index 병합은 멤버 순서대로 줄을 모으고, 같은 `vers`는 먼저 나온 멤버의 줄만 남겨요.
* 검색과 소유자는 DB와 다른 저장소가 필요해서 포맷이 아니라 서버(`src/service/cargo.rs`)가 처리해요.
  `Service::intercept`가 포맷보다 먼저 보고, hosted 쓰기 요청은 본문을 스풀한 뒤 저장소 잠금 안에서 처리해요.
  저장은 `cargo_crate_owners`(소유자)와 `cargo_crates`(검색용 설명)예요. 크레이트 이름은 소문자로 저장해요.
  설명은 다른 포맷의 프로젝트 설명처럼 2000자에서 잘라 저장해요.

**`cargo search`**: 응답은 `{"crates":[{name, max_version, description}], "meta":{"total"}}`, `per_page`는 기본 10, 1~100으로 맞춰요.

* hosted: 저장된 index 파일에서 찾아요. 질의가 이름(대소문자·`-`/`_` 무시)이나 설명의 일부면 맞아요.
  정확히 같은 이름을 먼저, 나머지는 이름 순이에요. `max_version`은 yank되지 않은 가장 높은
  semver 버전이고, 다 yank됐으면 가장 높은 버전이에요. 설명은 마지막 publish의 것이고,
  반입·번들로 들어온 크레이트는 설명이 비어 있어요.
* proxy: upstream의 `config.json`에서 `api`를 읽어 `{api}/api/v1/crates`에 넘겨요(crates.io면 `https://crates.io`).
  `config.json`이 다른 출처로 리다이렉트되어 왔으면 그 `api`에는 원격 비밀번호·토큰을 보내지 않아요.
  오프라인이거나 upstream이 실패하면 캐시된 index 파일에서 hosted처럼 찾아요(설명 없음).
* group: 멤버 순서대로 찾아 합치고, 같은 이름은 먼저 나온 멤버 것만 남겨요. `total`은 멤버 합계에서 겹친 수를 빼요.
  읽을 수 없는 멤버는 빼요. 익명 호출은 group이 익명 읽기를 허용하면 멤버도 읽어요(group으로 index를 받는 것과 같은 규칙).
  숨김 멤버만은 익명 검색에서 빼요(3.4).
  Cargo는 `auth-required`가 아닌 레지스트리에 검색할 때 토큰을 보내지 않아서, 멤버별 익명 읽기로 거르면 공개 group 검색이 비어요.

**`cargo owner`**: 소유자는 hosted 저장소의 크레이트별로 둬요. proxy·group에서는 405예요.

* 새 크레이트(index 파일이 없던 것)를 처음 publish한 사용자가 첫 소유자가 돼요.
* 소유자가 있는 크레이트는 소유자와 관리자(`admin` 역할, 토큰이면 `admin` 스코프도)만 publish·yank·unyank·소유자 변경을 해요. 그 밖에는 403이에요.
  저장소 쓰기 권한은 그 전에 따로 봐요(소유자도 쓰기 권한이 없으면 못 올려요).
* 소유자가 없는 크레이트(반입·번들로 들어와 index가 먼저 있던 것, 마지막 소유자 계정을 지운 것)는 저장소 쓰기 권한으로 판단해요.
  이후 publish해도 소유자가 생기지 않고, `--add`로 소유자를 넣으면 그때부터 소유자 규칙을 따라요.
* 목록은 로그인한 사용자의 읽기 권한이면 돼요. 소유자는 계정 이름이라 공개 저장소에서도 익명 호출은 `401`이에요(`cargo owner`는
  늘 토큰을 보내요). 응답 `{"users":[{id, login, name: null}]}`. 추가·삭제 본문은 `{"users":[...]}`, 응답은 `{"ok":true,"msg":…}`.
* 없는 사용자가 하나라도 있으면 아무것도 바꾸지 않고 404, 없는 크레이트도 404예요. 초대 절차 없이 바로 소유자가 돼요.
* 소유자를 모두 지우는 요청은 400이에요. 소유자가 0명이면 다시 모든 쓰기 사용자에게 열리기 때문이에요.
  사용자를 지우면 그 사용자의 소유 기록도 지워져서, 마지막 소유자를 지우면 크레이트는 소유자 없는 상태로 돌아가요.
* 크레이트의 모든 버전을 지워도 소유자 기록은 남아요(이름이 소유자에게 묶여 있어요). 관리자는 그대로 올릴 수 있어요.

확인한 클라이언트: cargo 1.99로 `search`(hosted, group + crates.io proxy), `owner --add/--remove/--list`,
소유자가 아닌 사용자의 publish 403.

### 3.4 공개 범위와 비활성

저장소마다 공개 범위(`settings.visibility`)와 켜짐 상태(`active`)가 있어요. 코드는 `src/visibility.rs`와 `src/ops/repo_active.rs`예요.

| 공개 범위 | 설정 | 익명 읽기 | 익명 목록·검색 | 로그인한 사용자 |
|---|---|---|---|---|
| 공개 `public` | `anonymousRead: true` | 돼요 | 보여요 | 읽기 권한대로 |
| 숨김 `hidden` | `visibility: hidden` | 돼요 | 안 보여요 | 읽기 권한이 있으면 읽고, 목록·검색에도 보여요 |
| 비공개 `private` (기본) | `anonymousRead: false` 또는 생략 | 안 돼요(401) | 안 보여요 | 읽기 권한대로 |

**설정 형식**. config 파일, DB의 `config_json`, REST, 콘솔이 같은 규칙으로 읽어요.

* `anonymousRead`만 있으면 `true`는 공개, `false`와 생략은 비공개예요. 새 저장소의 기본값도 비공개예요.
* `visibility`는 `public`, `hidden`, `private`예요. `anonymousRead`와 함께 보내면 서로 맞아야 해요(`true`는 공개·숨김, `false`는
  비공개). 어긋나면 어느 쪽을 믿을지 알 수 없어서 받지 않아요(config 파일은 시작 실패, REST 400, 콘솔 `bad_request`).
* 저장하고 보여 줄 때는 숨김에만 `visibility`를 써요. 공개는 `{"anonymousRead": true}`, 비공개는 `anonymousRead: false`(저장할 때는
  생략), 숨김은 `{"anonymousRead": true, "visibility": "hidden"}`이에요. 조회한 `settings`를 그대로 다시 보내도(`PUT`) 공개 범위가
  유지돼요. `visibility`를 새로 넣을 때는 `anonymousRead`를 빼고 보내요. `GET /api/admin/repos`의 요약은 `settings.visibility`를 항상 보여 줘요.
* `PUT`은 설정을 통째로 바꿔요. `visibility`를 모르는 클라이언트가 아는 키만 골라 `anonymousRead: true`를 보내면 숨김 저장소는
  공개가 돼요.

**목록**. 저장소나 그 내용을 늘어놓는 곳과 보이는 범위예요.

| 어디 | 누가 보나 | 숨김·비공개 | 비활성 |
|---|---|---|---|
| `GET /api/admin/repos`, `GET /api/admin/repos/{name}`, 콘솔 `repos` 주제 | 관리 권한(3.7의 표). 콘솔은 admin | 모두 보여요 | `active: false`로 보여요 |
| `npm search` | 호출자 | 익명은 공개 저장소의 패키지만, 로그인하면 읽기 권한이 있는 저장소만 | 빼요(그 주소의 검색은 403) |
| `cargo search` | 호출자 | 익명에게 숨김 저장소를 빼요. 비공개 멤버는 읽을 수 있는 group 안에서는 보여요 | 빼요(그 주소의 검색은 403) |
| `GET /metrics` | admin과 `system_manager`(3.7), `metrics.anonymous: true`면 누구나 | 이름이 모두 나와요 | 나와요 |

* 검색은 group의 멤버마다 따로 봐요. 공개 group의 익명 검색에도 숨김 멤버의 패키지는 안 나와요. 내려받기는 group의
  권한만 보니 이름을 알면 group 주소로도 받아요.
* 숨김 저장소 주소로 하는 익명 검색은 401이 아니라 빈 결과(200)예요. 읽을 수는 있지만 늘어놓지 않아요. Cargo는 `auth-required`가
  아닌 레지스트리를 검색할 때 토큰을 보내지 않아서, 숨김 Cargo 저장소의 `cargo search`는 `cargo login`을 해 두어도 비어요.
* 이름을 알고 받는 메타데이터(`maven-metadata.xml`, packument, Cargo index, Docker `tags/list`, NuGet registration)는 목록이 아니라
  읽기예요. 숨김에서도 익명으로 받아요. 숨김 저장소에서 막는 것은 검색과 둘러보기(Maven 디렉터리 목록)뿐이에요.
* 둘러보기 화면의 저장소 목록과 검색(5장)은 `visibility::listed`를 따라요. 익명에게는 공개만, 로그인한 사용자에게는 읽기 권한이
  있는 것만 보여 줘요. 이름으로 연 저장소의 내용은 다운로드처럼 읽을 수 있으면 보여서, 숨김 저장소도 이름을 알면 익명으로 둘러봐요(5.5).
  비활성 저장소는 관리 목록(위 표의 첫 줄)에만 상태와 함께 두고 다른 사용자의 목록과 검색에서는 빼요.

**없는 저장소**. 익명 호출자는 없는 이름과 읽을 수 없는 저장소를 구별하지 못해요. `/repository/{repo}/…`의 모든 메서드,
`/v2/`, 둘러보기 REST(5.5)에서 둘 다 `401`이고, 비공개 저장소는 비활성이어도 같아요. 로그인한 사용자에게는 없으면 `404`예요.
클라이언트가 자격 증명 없이 먼저 부르는 경로만 예외라서 그 이름의 저장소가 있다는 것이 드러나요: NuGet 서비스 인덱스와
npm 로그인 경로(3.2).

**비활성**. 콘솔 명령 `repo.setActive { name, active }`나 `PUT /api/admin/repos/{name}/active`(본문 `{ "active": false }`)로 바꿔요.
감사 기록 `repo.disable`·`repo.enable`(대상은 저장소 이름)과 `repos`의 `upsert`가 남고, 이미 그 상태면 아무 일도 하지 않아요.
`settings`와 따로 저장해서(`repositories.active`) 설정을 바꿔도 상태는 그대로예요.

* `/repository/{repo}/…`의 모든 메서드가 `403 repository is disabled`예요. 익명, 로그인, admin 모두 같고 권한보다 먼저 답해요.
  보낸 자격 증명은 먼저 확인하고, 익명 호출자에게 비공개 저장소는 비활성이어도 `401`이에요(아래 "없는 저장소").
  npm 로그인 경로(`-/user/…`, `-/v1/login`, `-/v1/done/…`, 브라우저 로그인 화면과 제출)와 검색도 같아요.
* `/v2/`는 `403 DENIED`예요. 익명 규칙은 위와 같아요. 저장소의 도메인(`docker.domain`)으로 오면 핑과 `/v2/token`도 403이에요. 다른 호스트의 `/v2/token`은
  토큰은 주지만 비활성 저장소의 권한을 담지 않아요. cross-mount의 `from`이 비활성이면 연결하지 않고 업로드 세션을 열어요.
* group은 비활성 멤버를 없는 것처럼 건너뛰어요(첫 히트, 병합과 그 체크섬, 검색, referrers, proxy 멤버의 캐시와 upstream 요청).
  중첩 group도 같고, 남는 멤버에 없으면 404예요. 다만 hosted 우선(3.1)은 남아요. 비활성 hosted 멤버가 가진 패키지는 뒤의
  proxy 멤버에서도 받지 않아서, hosted를 꺼 둔 동안 같은 이름의 공개 패키지가 대신 나가지 않아요.
* 내용을 읽거나 넣는 작업은 `409 conflict`예요: 폴더·아카이브 반입, Maven 좌표 올리기, 캐시 만료, 정리(미리보기 포함), 번들
  내보내기(저장소를 적었을 때)와 가져오기(대상). 저장소를 적지 않은 내보내기는 비활성 저장소를 빼고, 주기 정리는 돌지 않아요.
* 관리는 계속 돼요: 설정 보기·바꾸기, 콘솔의 파일 목록과 삭제, 네거티브 캐시 비우기, 저장소 삭제. MCP `assets.list`는 클라이언트
  읽기라서 `conflict`예요. 블롭 GC와 검증은 비활성 저장소의
  파일도 지키고 확인해요.
* 이미 처리 중인 요청과 작업은 설정 변경 때처럼 시작할 때의 정의로 끝나요. 도는 반입이나 번들 가져오기를 바로 멈추려면
  작업을 멈춰요(`jobs.cancel`).
* 꺼 둔 시간도 정리 정책의 "쓰지 않은 기간"에 들어가요. `unusedDays`와 `every`가 있는 proxy를 오래 꺼 두었다가 켜면 곧바로 주기
  정리가 캐시를 지울 수 있으니, 망분리 사이트에서는 켜기 전에 정책을 확인해요.

### 3.5 Maven (`maven2` 포맷): 체크섬 검증과 배포 규칙

**올라온 체크섬**(`.sha1`·`.md5`·`.sha256`·`.sha512`)은 `Format::verify_checksum`(기본 구현 있음)이 같은 저장소에
저장된 원래 파일과 맞춰 봐요. 서버는 본문 앞 4KiB만 넘기고, 포맷은 첫 단어를 대소문자 없이 비교해요(`sha1sum`처럼
파일 이름이 붙은 줄도 돼요).

| 경우 | 응답 | 저장 |
|---|---|---|
| 원래 파일과 다름 | 400, `sha1 checksum "…" does not match the stored …` | 안 해요 |
| 같음 | 201 | 안 해요. 이미 저장된 같은 경로의 체크섬도 지우고, 읽을 때 `synthesize`가 계산해 줘요 |
| 서버가 다시 만드는 `maven-metadata.xml`의 체크섬 | 201 | 안 해요(클라이언트 문서의 체크섬이라 맞춰 볼 수 없어요) |
| 원래 파일이 아직 없음 | 201 | 올라온 그대로 저장해요. 순서가 섞인 폴더 반입 때문이에요 |

일반 업로드, 폴더·zip 반입, 번들 가져오기가 모두 같은 `Service::store`를 지나서 똑같이 검사해요.

**블롭 검증**(`blobs.verify`, 콘솔 명령과 `POST /api/admin/blobs/verify`, 코드는 `src/ops/cleanup.rs`, `src/service/verify.rs`)은
DB가 아는 블롭을 storage마다 sha256 순서로 모두 다시 읽어 주소와 맞춰 봐요. 포맷과 상관없이 모든 저장소의 블롭이 대상이에요.
결과는 `{ scanned, bytes, corrupt, missing, bad: [{ storage, sha256, actual, assets }], cancelled }`이고, `bad`에는 처음 20개를,
`assets`에는 그 블롭을 쓰는 `저장소/경로`를 5개까지 적어요(`actual`이 `null`이면 내용이 없어진 것). 고치거나 지우지 않아요.
읽는 사이 지워진 블롭(삭제, GC)은 세지 않아요. 한 번에 하나만 돌고(`conflict`), 감사 기록은 `blobs.verify`예요.
테스트는 `tests/maven.rs`, `tests/console.rs`예요.

**배포 규칙**: Maven 배포 정책은 룰의 `write` 항목이에요. 내장 룰셋(`formats/maven2.yaml`)에는 넣지 않아서 기본으로는 꺼져 있고,
저장소의 `ruleOverrides`로 켜요. 룰 엔진(`goatgan-rules`)의 항목이라 다른 포맷의 룰에도 쓸 수 있어요.

| 규칙 | `ruleOverrides` | 어기면 |
|---|---|---|
| 릴리스만 받기 (SNAPSHOT 금지) | `snapshot: { write: { allow: false } }` | 400 |
| SNAPSHOT만 받기 (릴리스 금지) | `release: { write: { allow: false } }` | 400 |
| SNAPSHOT 덮어쓰기 금지 | `snapshot: { write: { redeploy: deny } }` (릴리스는 원래 `deny`) | 409 (redeploy 규칙과 같은 응답) |
| 토큰으로만 배포 | 룰마다 `write: { requireToken: true }` (예: `release`, `snapshot`, `checksum`, `metadata`) | 401 |

```yaml
repositories:
  - name: maven-releases
    format: maven2
    kind: hosted
    ruleOverrides:
      snapshot: { write: { allow: false } }
      release: { write: { requireToken: true } }
```

* `allow: false`는 업로드 전에(본문을 읽기 전 `check_put`) 거절해요. 체크섬·서명(`ttl: inherit` 룰)은 원래 파일의 룰도 따라서
  SNAPSHOT jar를 막으면 그 `.sha1`도 막혀요. 아티팩트 수준 `maven-metadata.xml`은 버전이 아니라서 어느 쪽에서도 받아요.
  반입과 번들 가져오기도 같은 검사를 지나서 막힌 파일은 실패로 세요. Docker blob mount도 같은 검사를 지나고, 막히면
  클라이언트가 내용을 올리는 흐름(202)으로 가서 그 업로드가 거절돼요.
* 정책 위반은 400이에요. 쓰기 권한이 없는 403과 구별되고, 서비스 오류 종류를 늘리지 않으려는 결정이에요.
* `requireToken`은 `/repository/{repo}/{path}` PUT과 아래의 포맷 요청에서 확인해요. 비밀번호 로그인(Basic 비밀번호,
  콘솔 세션)이면 401이고, `goatgan_` 토큰(Basic의 비밀번호 자리나 Bearer)이면 지나가요. 콘솔의 파일 올리기도 같은 PUT이라
  막혀요. 삭제에는 적용하지 않아요.
* 포맷이 직접 답하는 쓰기 요청(npm publish·dist-tag, `cargo publish`·yank, NuGet push)은 요청 주소가 아니라 저장하는
  파일마다 그 파일의 룰로 `allow`와 `requireToken`을 확인해요. 예를 들어 npm `tarball` 룰의 `requireToken`은 비밀번호로
  한 `npm publish`를 401로 막고, 그 요청이 이미 저장한 파일은 지워요. 일반 업로드 뒤 포맷 훅이 다시 만드는 파생 파일
  (Maven `maven-metadata.xml` 등)은 검사하지 않아요. 관리 API의
  Maven 좌표 업로드(`/api/admin/repos/{name}/upload/maven`), 반입, 번들 가져오기에는 적용하지 않아요.
* POM이 경로의 좌표와 맞는지 확인해요(`validate_pom`, 400).

확인한 클라이언트: Gradle 9.1.0(`maven-publish`). publish가 올린 `.sha1`·`.md5`·`.sha256`·`.sha512`가 통과하고, 다른 프로젝트가
의존성으로 받아 실행해요. 손으로 올린 틀린 `.sha1`은 400이에요. 같은 버전을 다시 publish하면 Gradle 9가 jar를 같은 바이트로
다시 만들어서 내용이 같아 통과하고, 내용이 다른 PUT은 409예요.

### 3.6 Docker / OCI (`docker` 포맷)

이미지 저장소는 OCI Distribution Spec v2를 `/v2/`에서 제공해요. 이 프로토콜은 응답 헤더(`Location`, `Docker-Content-Digest`,
`Range`), 여러 요청에 걸친 업로드 세션, 수 GB짜리 레이어 스트리밍이 필요해서 `Format::intercept`(본문 600MB 제한,
응답 헤더 없음) 대신 서버 모듈 `goatgan-server/src/oci.rs`가 처리해요. 포맷(`goatgan-formats/src/docker.rs`)은 HTTP 없이
저장 경로, 이름·태그·다이제스트 규칙, 매니페스트 해석(`subject`, `artifactType` 포함), upstream 요청, 그룹 태그 병합을 맡아요. 읽기는 일반 파이프라인
(`Service::get`: hosted, proxy 캐시, group)을 그대로 타요.

**이름 매핑**: 이미지 이름의 첫 부분이 Goatgan 저장소 이름이에요. 포트 하나로 모든 저장소를 쓰려는 결정이에요.
도메인을 따로 주고 싶으면 아래 **사용자 도메인**을 써요.

| 클라이언트 | 저장소 | 이미지 |
|---|---|---|
| `docker push host:8081/docker-hosted/team/app:1.0` | `docker-hosted` | `team/app` |
| `docker pull host:8081/docker-hub/library/alpine:3` | `docker-hub` | `library/alpine` |
| `docker pull host:8081/docker-hub/alpine:3` | `docker-hub` | `alpine` (Docker Hub에는 `library/alpine`으로 요청) |
| `docker pull host:8081/docker/alpine:3` | `docker`(group) | `alpine` |

* 저장소 이름이 Docker 이름 규칙(소문자, 숫자, `.` `_` `-`)을 따라야 클라이언트가 쓸 수 있어요.
  이미지 부분이 없는 이름(`host:8081/docker-hosted:1`)은 `NAME_INVALID`예요.
* 같은 자산이 `/repository/{repo}/{저장 경로}`에도 보여요. 읽기는 그대로 되고, 쓰기(반입, 번들 이송)는 내용 해시와
  매니페스트 형식을 검사해요. blob과 manifest는 경로의 다이제스트와 내용이 같아야 저장돼요.

저장 경로(`formats/docker.yaml`). 이름 구성 요소는 `_`로 시작할 수 없어서 표시가 이미지 이름과 겹치지 않아요.

| 저장 경로 | 내용 | proxy 캐시 |
|---|---|---|
| `<이미지>/_blobs/sha256/<hex>` | 레이어, 이미지 config | 영구 |
| `<이미지>/_manifests/sha256/<hex>` | manifest, index (다이제스트로) | 영구 |
| `<이미지>/_tags/<태그>` | 태그가 가리키는 manifest (같은 바이트라 같은 블롭) | 10분, 오류 시 stale |
| `<이미지>/_taglist.json` | `{"name","tags"}` (hosted는 태그가 바뀔 때 `on_changed`가 다시 만들어요) | 10분, 그룹은 `oci-tags` 병합 |
| `<이미지>/_referrers/sha256/<hex>` | proxy가 받은 upstream의 referrers 응답 (hosted는 쓰지 않아요) | 10분, 오류 시 stale |

**인증과 토큰 교환**: 자격 증명이 없거나 틀린 요청은 `401`과 Bearer 챌린지를 받아요.

```text
WWW-Authenticate: Bearer realm="<server.baseUrl>/v2/token",service="<baseUrl의 호스트>",scope="repository:<이름>:pull"
```

* `scope`의 이름은 클라이언트가 쓴 이름 그대로예요(`docker-hosted/team/app`, 도메인에서는 `team/app`). 쓰기는 `pull,push`,
  `/v2/` 핑에는 `scope`가 없어요. `server.baseUrl`이 비어 있으면(테스트) 요청의 `Host`로 realm을 만들어요.
* `GET /v2/token?service=&scope=…`(`scope`는 여러 번, 또는 공백으로 나눠서)이 Basic 자격(비밀번호나 `goatgan_` 토큰)을 받아
  `{token, access_token, expires_in: 300}`을 줘요. 비밀번호는 `auth::authenticate`를 거쳐 콘솔·Basic 로그인과 같은 실패 스로틀링(`429`)을
  받아요. 자격 증명이 틀리면 `401` + `Basic realm="goatgan"`, 이 엔드포인트가 준 토큰으로는 새 토큰을 받을 수 없어요.
  `POST /v2/token`은 405예요. docker는 이것을 먼저 시도한 뒤 `GET`으로 받아요.
* 토큰의 권한은 사용자 권한 ∩ 요청한 scope예요. 저장소마다 `pull`은 읽기, `push`·`delete`·`*`는 쓰기를 원하고,
  사용자가 가진 만큼만 담아요(reader가 `pull,push`를 원하면 읽기만). `goatgan_` 토큰으로 받았으면 그 토큰의 스코프도 상한이에요.
  scope에 없는 저장소는 이 토큰으로 `403 DENIED`예요. 자격 증명 없이 받은 익명 토큰은 아무 권한도 없고, 공개·숨김
  저장소의 익명 읽기만 그대로 돼요. 로그아웃한 podman의 빈 Basic(`Og==`)도 익명이에요.
* 토큰은 DB에 저장하지 않아요. `oci.<claims>.<HMAC-SHA256>` 형식의 서명된 값이고, 키는 시작할 때 만들어 메모리에만 둬요.
  수명은 5분이고, docker·podman은 만료되면 저장해 둔 자격으로 다시 받아요. 재시작하면 모든 토큰이 무효가
  되지만 다음 명령이 새로 받아요. 요청마다 사용자의 현재 역할과 저장소 권한을 다시 보고, `goatgan_` 토큰으로 받은 토큰은 그
  `goatgan_` 토큰이 아직 있는지(취소·만료되지 않았는지) 확인해요. 그래서 사용자 삭제나 토큰 취소는 바로 반영돼요.
  5분짜리 토큰이 사용자의 토큰 목록을 채우지 않도록 DB에 행을 만들지 않아요.
* realm은 `/v2/token`이에요. 이미지 경로가 항상
  `/v2/<이름>/(manifests|blobs|tags|referrers)/…`로 끝나서 `/v2/token`과 겹칠 수 없어요(도메인에서 `token` 이미지도 괜찮아요).
* Basic(비밀번호, `goatgan_` 토큰)과 `Bearer goatgan_...`를 바로 보내는 요청도 받아요. 이때 비밀번호는 요청마다
  Argon2 검증을 하니 CI에서는 토큰을 권해요. 권한은 다른 경로와 같아요(읽기 = GET/HEAD, 나머지는 쓰기).

**사용자 도메인**: `settings.docker.domain`(예: `registry.example.com`, 포트를 붙여도 돼요)을 준 Docker 저장소는 `Host`가
그 도메인인 요청에서 레지스트리 루트를 차지해요. `docker push registry.example.com/team/app:1`은 그 저장소의 `team/app`이에요.

* 다른 호스트로 오는 `/v2/<저장소>/<이미지>` 주소는 그대로 돼요. 같은 이미지를 두 이름으로 받을 수 있어요.
* 도메인 호스트에서는 이름 전체가 이미지예요. 그 호스트로 `/v2/<다른 저장소>/<이미지>`를 쓰면 도메인 저장소 안의 이미지로 봐요.
  응답의 `Location`·`Link`, 챌린지의 `scope`, cross-mount의 `from`도 클라이언트가 쓴 이름(저장소 없는 이름) 그대로예요.
* 챌린지의 realm은 그 도메인(`<baseUrl의 scheme>://<Host>/v2/token`)이에요. 도메인으로만 닿는 클라이언트도 토큰을 받을 수
  있고, 토큰 엔드포인트가 `Host`로 저장소를 알아요. `Host`에 포트가 붙어도 도메인과 맞으면 같은 저장소예요.
* 도메인은 Docker 저장소에만, 소문자 호스트 이름(`host` 또는 `host:port`)으로, 저장소 하나에만 줄 수 있어요(아니면 400·409).
  도메인을 주거나 바꾸는 것은 `admin`만 해요. 그 호스트의 레지스트리 전체(다른 저장소 이미지 이름까지)를 가져가기
  때문이에요. 그대로 두거나 비우는 것은 `repo:edit`로 돼요.
  관리 API·콘솔 설정에서 바꾸면 바로 반영돼요. 비우면 해제예요. config 파일로 만든 저장소는 이 검사를 거치지 않아서 겹치면
  이름순 첫 저장소가 받아요.
* `Host` 헤더만 봐요. 리버스 프록시는 원래 `Host`를 넘겨야 해요(nginx `proxy_set_header Host $host;`).
  `X-Forwarded-Host`는 누구나 보낼 수 있어서 저장소 선택에는 쓰지 않아요.
* DNS와 TLS 인증서는 운영자가 맞춰요. 도메인은 Docker 저장소 설정이고 다른 포맷의 경로를 바꾸지 않아요.

**지원 범위**

* manifest·blob GET/HEAD (sha256만 지원), 응답에 `Docker-Content-Digest`, manifest는 저장된 `mediaType`을 `Content-Type`으로.
* blob `Range`: GET/HEAD에 `Accept-Ranges: bytes`. `Range: bytes=a-b`, `a-`, `-n` 하나는 `206 Partial Content`와
  `Content-Range: bytes a-b/크기`, 끝이 크기를 넘으면 마지막 바이트까지예요. 만족할 수 없는 범위(시작 ≥ 크기, 시작 > 끝,
  `-0`, 숫자 아님)는 `416 RANGE_INVALID`와 `Content-Range: bytes */크기`예요. 다른 단위나 여러 범위는 무시하고 전체(200)를 줘요.
  블롭 저장소의 `BlobStore::open_range`로 필요한 부분만 읽어요(로컬은 seek, S3는 범위 GET, 기본 구현은 앞부분을 읽고 버려요).
  proxy가 처음 받는 blob도 다 받아 저장한 뒤 범위만 보내요.
* 업로드: monolithic(`POST ...?digest=`), chunked(`POST` → `PATCH`… → `PUT ?digest=`, `Content-Range` 확인과 `416`,
  상태 `GET`, 취소 `DELETE`), cross-mount(`POST ?mount=<digest>&from=<저장소>/<이미지>`). mount는 읽기 권한이 있는
  저장소(hosted나 proxy 캐시)에 blob이 있으면 바이트 복사 없이 자산만 연결하고, 없거나 대상 저장소의 `blob` 룰이
  업로드를 받지 않으면 일반 업로드 세션을 열어요.
* 업로드 세션은 메모리에 있어요. 1시간 동안 쓰지 않으면 정리하고, 재시작하면 사라져서 클라이언트가 처음부터 다시 올려요.
  한 사용자가 동시에 열 수 있는 세션은 256개이고, 넘으면 `429 TOOMANYREQUESTS`예요(끝내거나 `DELETE`로 취소하면 다시 열려요).
  본문은 데이터 폴더의 스풀 폴더(2.1)에 이어 쓰며 sha256을 계산해요(크기 제한 없음).
* manifest PUT은 4MiB 이하, `schemaVersion: 2`, OCI manifest/index와 Docker schema 2/manifest list만 받아요.
  참조하는 blob(`MANIFEST_BLOB_UNKNOWN`)과 index의 하위 manifest(`MANIFEST_UNKNOWN`)가 같은 이미지에 먼저 있어야 해요.
  `urls`가 있는 foreign layer는 검사하지 않아요. Docker schema 1은 받지 않아요.
* 태그 목록(`n`, `last`, 다음 페이지 `Link`), 삭제(태그는 태그만, 다이제스트는 그 manifest와 가리키는 태그 전부, blob).
  삭제는 hosted만 되고 `202`예요.
* referrers API(OCI 1.1): manifest PUT에 `subject`가 있으면 `oci_referrers` 테이블(행은 그 manifest 자산이
  지워지면 같이 지워져요)에 기록하고 응답에 `OCI-Subject: <subject 다이제스트>`를 줘서 클라이언트가 태그 방식(`sha256-<hex>`)으로
  돌아가지 않게 해요. subject manifest가 아직 없어도 받아요(스펙대로). `GET /v2/<이름>/referrers/<다이제스트>`는 OCI image index로
  `mediaType`, `digest`, `size`, `artifactType`(manifest의 `artifactType`, 없으면 config의 `mediaType`), `annotations`를 줘요.
  `?artifactType=`으로 거르면 `OCI-Filters-Applied: artifactType`을 붙여요. 아무것도 가리키지 않는 subject는 빈 index(200)이고,
  같은 저장소의 같은 이미지 안 manifest만 나와요. 읽기 권한이 필요해요.
  * proxy: upstream의 `/v2/<이름>/referrers/<다이제스트>`를 `<이미지>/_referrers/sha256/<hex>`에 10분 캐시해요. upstream이 404
    (API 없음 포함)거나 닿지 않으면 빈 index예요. upstream의 태그 방식 referrers는 태그로 그대로 받을 수 있어요.
  * group: 멤버를 순서대로 모아 다이제스트가 같으면 앞의 것만 둬요(hosted는 DB, proxy는 위 캐시).
  * 반입·번들로 들어온 manifest는 `oci_referrers`에 기록이 없어 목록에 나오지 않아요(필요하면 다시 push).

**proxy**: upstream URL은 레지스트리 루트예요(`https://registry-1.docker.io`, `https://ghcr.io`, 끝에 `/v2`가 있어도 돼요).

* `401` + Bearer 챌린지를 받으면 realm에서 토큰을 받아 한 번 더 보내요(Docker Hub, GHCR, Harbor가 쓰는 방식).
  proxy 설정의 `username`/`password`는 이 토큰 요청에 쓰고, https realm이나 upstream과 같은 호스트일 때만 보내요.
  다른 출처로 리다이렉트된 곳의 챌린지는 따르지 않아요. realm을 마음대로 정해 비밀번호를 받아 갈 수 있기 때문이에요.
  토큰은 만료 전까지 메모리에 두지만, 요청은 매번 토큰 없이 먼저 보내서 upstream 요청이 두 번 나가요.
* 토큰을 받고도 `401`/`403`이면(Docker Hub가 없거나 비공개인 저장소에 주는 응답) 404로 보고 네거티브 캐시해요.
* Docker Hub(호스트 `registry-1.docker.io`, `docker.io` 등)에는 `/`가 없는 이름에 `library/`를 붙여 요청해요.
  저장 경로는 클라이언트가 쓴 이름 그대로라 group의 hosted 멤버와 경로가 같아요.
* manifest 요청에는 `Accept`(OCI index·manifest, Docker manifest list·schema 2)를 붙여요.
* 태그로 받은 manifest는 다이제스트 경로에도 연결해서, 그 다이제스트로 받는 pull과 오프라인 pull이 캐시를 써요.
* upstream이 준 내용이 다이제스트와 다르면 저장하지 않고 `502`예요. 오프라인·네트워크 모드는 다른 proxy와 같아요
  (오프라인이면 캐시만, 만료된 태그도 제공). 큰 레이어도 다른 포맷의 proxy처럼 다 받은 뒤 보내요.

**group**: 멤버를 순서대로 찾아 첫 히트를 주고, 태그 목록은 `oci-tags`로, referrers는 멤버 결과를 합쳐요. group과 proxy에는 push할 수 없어요
(`405 UNSUPPORTED`).

**중복 저장 없음**: blob과 manifest는 내용 sha256으로 블롭 저장소에 들어가서 같은 레이어는 저장소·이미지가 달라도 파일 하나예요.
cross-mount와 다이제스트 연결은 블롭 참조만 늘려요.

**Docker가 쓰는 `Format` trait 메서드**(기본 구현 있음): `upstream_request(upstream_url, path)`는 upstream 경로와 헤더를 돌려줘요
(기본은 `upstream_path`, 헤더 없음). `content_sha256(path)`는 내용 주소 경로가 가져야 할 해시예요. hosted 저장(`Service::store`)과
proxy 수신(`Service::fetch`)이 이 값으로 검사해요.

```yaml
repositories:
  - { name: docker-hosted, format: docker, kind: hosted }
  - { name: docker-hub, format: docker, kind: proxy, proxy: { url: "https://registry-1.docker.io" } }
  - name: docker
    format: docker
    kind: group
    anonymousRead: true
    group: { members: [docker-hosted, docker-hub] }
    docker: { domain: registry.example.com }   # 선택: docker pull registry.example.com/alpine:3
```

TLS가 없으면 클라이언트에 insecure registry 설정(`docker`의 `insecure-registries`, podman의 `--tls-verify=false`)이 필요해요.

**테스트와 확인한 클라이언트**

* `tests/oci.rs`의 `referrers_api`·`blob_ranges`·`token_exchange`·`custom_domain`, 그리고 실제 바이너리에 curl로
  `OCI-Subject`, `artifactType` 거르기, `curl -r` 206·416, 토큰 교환, `Host`를 바꾼 push와 저장소 이름 주소로 같은 이미지 받기를 확인해요.
* docker 29.8.2(Docker Desktop, WSL2): `docker login` → `push` → `pull`. 토큰을 받은 뒤 모든 요청을 `Bearer`로 보내고,
  pull할 때 부르는 referrers 요청(`GET /v2/<이름>/referrers/<digest>`, Bearer)도 통과해요. 도메인 주소(`localhost:5002/hello:1`)에
  push·pull하고 같은 이미지를 저장소 이름 주소(`localhost:5001/docker-dom/hello:1`)로도 pull하며, realm도 도메인으로 나와요.
* podman과 oras(`oras attach`/`discover`)로는 확인하지 않았어요.

### 3.7 권한: 역할과 토큰 스코프

요청의 권한은 **소유자의 권한(역할 + 저장소별 권한) ∩ 토큰의 스코프**예요. 비밀번호(Basic, 콘솔 세션)로 로그인하면
스코프 상한이 없고 역할만 봐요. 스코프는 상한일 뿐이라 소유자에게 없는 권한을 주지 않아요. 이름과 판정은
`src/permissions.rs`, 요청별 검사는 `src/authz.rs`, 계정 변경의 상승 방지는 `src/ops/authority.rs`에 있어요.

**역할**

| 역할 | 저장소 파일 | 관리 권한 | 콘솔 |
|---|---|---|---|
| `admin` | 모두 읽기·쓰기 | 전부 | 돼요 |
| `system_manager` | 모두 읽기·쓰기 (저장소별 권한은 보지 않아요) | `repo:*`, `system:*` | 안 돼요 |
| `user_manager` | 기본 읽기, 저장소별 권한 | `user:*` | 안 돼요 |
| `deployer` | 기본 읽기·쓰기, 저장소별 권한 | 없음 | 안 돼요 |
| `reader` | 기본 읽기, 저장소별 권한 | 없음 | 안 돼요 |

저장소별 권한(`read`·`write`·`admin`)은 파일 접근만 정해요. `admin` 권한을 받아도 그 저장소의 설정을 바꾸지는 못해요.

**스코프**

| 스코프 | 뜻 |
|---|---|
| `read` | 모든 저장소 읽기 |
| `write` | 모든 저장소에 올리기·지우기. 읽기는 포함하지 않아요 |
| `admin` | 아래 전부와 콘솔 |
| `repo:create`, `repo:delete`, `repo:edit` | 저장소 만들기, 지우기, 설정과 관리 작업 |
| `user:read`, `user:create`, `user:edit`, `user:delete` | 사용자·토큰 보기, 사용자 만들기, 역할·비밀번호·저장소 권한·토큰 바꾸기, 사용자 지우기 |
| `system:read`, `system:edit` | 설정·작업·감사 기록 보기, 서버 설정·번들·GC 바꾸기 |
| `repo:<이름>:read`·`write`·`edit` | 저장소 하나의 읽기, 쓰기, 설정 |

* 세분 스코프를 모두 넣어도 `admin`은 아니라서 콘솔과 서버 파일 반입은 `admin` 스코프만 돼요.
* 저장소 스코프는 저장소 id로 저장해요(`api_tokens.scopes`의 `repo#<id>:<동작>`). id는 다시 쓰지 않아서 저장소를 지우면 그
  스코프도 끝나고, 같은 이름으로 다시 만들어도 살아나지 않아요. 목록에는 이름으로 보여 주고 지운 저장소의 것은 빼요.
* 모르는 스코프가 섞인 토큰은 아무 권한도 없어요.
* Docker 토큰 교환(`/v2/token`)은 저장소 스코프까지 상한으로 봐요. push에는 `read`와 `write`가 둘 다 필요해요.
  `npm login` 토큰은 `read,write`라서 관리 역할이 로그인해도 관리 API는 못 써요.

**토큰이 자기보다 넓어지지 않게**

* 토큰으로 토큰을 만들 때(`POST /api/admin/tokens`, 사용자 토큰 API, 콘솔) 요청한 스코프를 모두 자기 것이 포함해야 해요.
  `write`는 `repo:<이름>:write`를 포함하고, `repo:edit`는 `repo:<이름>:edit`를 포함해요. 아니면 403이에요.
* 비밀번호 로그인은 상한이 없어서, 토큰이 **계정**을 만들거나 비밀번호·역할·저장소 권한을 바꾸는 것은 그 계정을 넘겨주는
  것과 같아요. 그래서 토큰은 바꾼 뒤의 계정이 할 수 있는 일(역할의 기본 권한 + 저장소별 권한)을 스코프로 모두 포함해야 해요.
  예: `user:create,read` 토큰은 `reader`만 만들고, `deployer`를 만들려면 `write`도, `admin`을 만들거나 그 비밀번호를
  바꾸려면 `admin`이 필요해요. 저장소 권한을 빼면 역할 기본 권한이 돌아오므로 그 기본 권한도 포함해야 해요.
  남의 이메일을 바꾸는 것도 비밀번호를 바꾸는 것과 같게 봐요. 그 주소로 재설정 메일을 받으면 계정을 가져갈 수 있어요.
  토큰으로 **자기** 계정의 비밀번호·이메일·표시 이름을 바꾸는 것은 스코프와 상관없이 403이에요(4장).
* 자동 정리 정책(`settings.cleanup`)을 새로 넣거나 바꾸면 나중에 파일이 지워져서, 직접 정리할 때처럼 `write`도 필요해요.
* group 저장소를 만들거나 설정을 바꾸는 토큰은 결과 group이 읽게 하는 저장소(속한 group까지)를 모두 읽을 수 있어야 해요.
  저장소 하나로 좁힌 토큰이 다른 저장소를 group에 넣어 꺼내 읽지 못해요.
* 만료는 보지 않아요. 토큰으로 만든 토큰은 더 오래 살 수 있고, 만든 토큰을 폐기해도 남아요.

**토큰 값 보관**

에이전트나 서버에 넣어 두는 고정 토큰은 값을 잃어버리기 쉬워서, 만들 때 고르면 값을 다시 볼 수 있어요.
기본은 해시만 남겨요.

* `tokens.create`의 `keep: true`(콘솔 새 토큰 화면의 "값 보관하기")로 만든 토큰만 보관해요. REST·`npm login`·Docker
  토큰 교환으로 만든 토큰은 보관하지 않아요.
* 값은 AES-256-GCM으로 암호화해 `api_tokens.secret`에 둬요. 키는 `<data.dir>/token.key`(32바이트 hex)이고, 처음 보관할 때
  만들어요(Unix는 0600). 그 행의 토큰 해시를 AAD로 써서 암호문을 다른 행으로 옮기면 열리지 않고, 연 값의 해시도 다시 맞춰 봐요.
  코드는 `src/token_vault.rs`예요.
* 값은 콘솔 명령 `tokens.reveal`로만 봐요. 비밀번호로 로그인한 연결이어야 하고(토큰으로는 다른 토큰 값을 못 봐요),
  자기 비밀번호를 다시 넣어야 해요. 틀린 비밀번호는 로그인 실패처럼 스로틀링해요. 볼 때마다 감사 기록 `token.reveal`이 남아요.
* **DB와 `token.key`가 함께 새면 보관한 토큰 값이 모두 드러나요.** DB만 새면 드러나지 않아요. 백업할 때 두 파일을 따로
  두세요. `token.key`를 잃으면 보관한 값은 다시 볼 수 없지만 토큰은 해시로 계속 인증돼요.
* 폐기하면 보관한 값도 함께 지워요.

**관리 역할의 상승 방지**

* `user_manager`는 `deployer` 계정을 만들고 비밀번호를 정하고 토큰을 발급할 수 있어서, 그 계정을 거치면 저장소에 쓸 수
  있어요(그 계정이 가진 Cargo 크레이트 소유권도요). 사용자 관리에 딸린 권한이라 막지 않아요. `user_manager`는
  `deployer`만큼 믿는 사람에게 주세요. 같은 까닭으로 `user_manager`의 `user:*` 토큰에 `write`를 넣으면 `deployer` 계정을
  넘겨줄 수 있어요.
* `user_manager`는 `deployer`·`reader` 계정만 만들고 바꾸고 지워요. `admin`·`system_manager`·`user_manager` 계정의 비밀번호,
  이메일, 표시 이름, 역할, 저장소 권한, 토큰은 바꾸지 못하고(목록은 봐요), 누구도 그 역할로 올리지 못해요. 자기 역할과 저장소
  권한도 못 바꿔요. 자기 토큰은 관리하고, 비밀번호 로그인이면 자기 비밀번호·이메일·표시 이름을 바꿔요.
* 남의 토큰에는 `admin`만 관리 스코프를 줘요. 지금은 쓸모없어도 그 사용자의 역할이 오르면 살아나기 때문이에요.
* `system_manager`는 사용자 API로 사용자·권한·남의 토큰을 보지도 바꾸지도 못해요. 감사 기록(`system:read`)에는 사용자
  이름과 권한 변경이 남아 있고, 저장소를 지우면 그 저장소의 권한도 함께 지워져요.
* 서버의 파일을 읽는 반입(`import`의 `path`, `bundles/import`의 `path`)은 `admin`만 해요. 데이터 폴더(`setup.code`, DB)를
  저장소로 반입해 읽을 수 있기 때문이에요. 서버 폴더 반입은 링크를 따라가지 않고, 파일을 연 뒤 실제 위치가 반입 폴더
  안인지 확인해요. 폴더에 쓸 수 있는 사람이 목록을 만든 뒤 파일이나 폴더를 링크로 바꿔도 밖의 파일은 읽지 않아요.
* 역할을 올리면 그 계정의 기존 비밀번호와 토큰, 이메일로 받는 재설정 링크가 새 권한을 얻어요. `user_manager`가 만든 계정을
  올릴 때는 비밀번호를 바꾸고 이메일과 토큰을 확인해요. 이메일은 콘솔 화면에 보이지 않아서 `GET /api/admin/users`로 봐요.
* 콘솔 세션은 `admin`에게만 만들고, 그 사용자가 `admin`에서 빠지면 남은 세션은 아무 권한도 없어요. 새 역할의 권한이 쿠키로
  넘어가지 않아요.
* **`repo:edit`는 센 스코프예요.** `read`·`write` 없이도 설정으로 저장소가 무엇을 제공하고 누가 읽는지를 바꿔요. 익명 읽기를
  켜면 내용이 공개되고, 프록시 주소를 바꾸면 이후에 받는 파일의 출처가 바뀌고, 캐시를 만료시키고, group 멤버 순서를 바꾸고,
  저장소를 비활성화하거나 다시 켜요. 내용을 보호해야 하는 자동화에는 주지 않아요.
* 저장된 원격 비밀번호와 토큰은 프록시 주소의 출처(scheme, 호스트, 포트)가 같을 때만 유지해요. 주소를 다른 서버로
  바꾸면 비밀번호를 함께 보내야 해서, 설정만 바꿀 수 있는 사람이 저장된 값을 다른 서버로 보내지 못해요.
* 남는 위험: 저장소를 만들거나 바꾸면 서버가 내부망 주소로 요청하게 할 수 있어요. 내부 저장소를 원격으로 쓰는 구성을
  위해 주소를 막지 않아요. 리다이렉트 검사(3.1)는 주소에 적힌 IP만 봐서, 이름이 내부 주소로 풀리는 호스트로 가는
  리다이렉트는 막지 못해요.

**관리 요청에 필요한 것** (`/api/admin/…`). "스코프"는 토큰에 필요한 것이고, "역할"은 비밀번호 로그인과 토큰 소유자에게
필요한 것이에요. `A` = `admin`, `S` = `system_manager`, `U` = `user_manager`. `repo:edit`가 필요한 곳은 그 저장소의
`repo:<이름>:edit`로도, 함께 적은 `write`는 `repo:<이름>:write`로도 돼요. 파일을 올리거나 지우는 동작은 `write`도, 내용을
꺼내는 동작은 `read`도 필요해요. 새 관리 경로를 표(`tests/permissions.rs`의 `routes`)에 넣지 않으면 테스트가 실패해요.

| 요청 | 스코프 | 역할 | 더 보는 것 |
|---|---|---|---|
| `GET /api/admin/repos` | `system:read` 또는 `repo:edit` | A S | |
| `POST /api/admin/repos` | `repo:create` | A S | group이면 멤버 읽기, `docker.domain`을 주면 `admin` |
| `GET /api/admin/repos/{name}` | `system:read` 또는 `repo:edit` | A S | |
| `PUT /api/admin/repos/{name}` | `repo:edit` | A S | group이면 멤버 읽기, 정리 정책을 바꾸면 `write`, `docker.domain`을 바꾸면 `admin` |
| `PUT /api/admin/repos/{name}/active` | `repo:edit` | A S | |
| `DELETE /api/admin/repos/{name}` | `repo:delete` | A S | `detach=true`면 group도 고치니 `repo:edit`도 |
| `DELETE /api/admin/repos/{name}/assets` | `repo:edit` + `write` | A S | |
| `POST /api/admin/repos/{name}/invalidate` | `repo:edit` | A S | |
| `POST /api/admin/repos/{name}/cleanup` (`dryRun` 포함) | `repo:edit` + `write` | A S | |
| `POST /api/admin/repos/{name}/import` (`uploadId`) | `repo:edit` + `write` | A S | |
| `POST /api/admin/repos/{name}/import` (`path`) | `admin` | A | 서버 파일 |
| `POST /api/admin/repos/{name}/upload/maven` | `repo:edit` + `write` | A S | |
| `POST /api/admin/uploads` | `repo:edit` (저장소 하나의 것도) | A S | 반입 요청에서 저장소를 다시 봐요 |
| `DELETE /api/admin/uploads/{id}` | `repo:edit` (저장소 하나의 것도) | A S | |
| `POST /api/admin/uploads/{id}/register` | `repo:edit` + `write` | A S | 본문의 저장소를 봐요 |
| `GET /api/admin/bundles` | `system:read` | A S | |
| `GET /api/admin/bundles/{file}` | `system:edit` + `read` | A S | |
| `PUT`·`DELETE /api/admin/bundles/{file}` | `system:edit` | A S | |
| `POST /api/admin/bundles/export` | `system:edit` + `read` | A S | |
| `POST /api/admin/bundles/import` (`file`) | `system:edit` + `write` | A S | `create`면 `repo:create`도 |
| `POST /api/admin/bundles/import` (`path`) | `admin` | A | 서버 파일 |
| `GET /api/admin/network` | `system:read` | A S | |
| `PUT /api/admin/network` | `system:edit` | A S | |
| `PUT /api/admin/server/endpoint` | `admin` | A | |
| `GET /api/admin/audit` | `system:read` | A S | |
| `GET /api/admin/jobs`, `GET …/jobs/{id}` | `system:read` | A S | 저장소 스코프만 있으면 `?wait=true`로 결과를 받아요 |
| `DELETE /api/admin/jobs/{id}` | `system:edit` | A S | |
| `POST /api/admin/rules/reload` | `system:edit` | A S | |
| `POST /api/admin/gc` | `system:edit` | A S | |
| `POST /api/admin/blobs/verify` | `system:edit` | A S | |
| `GET /api/admin/users` | `user:read` | A U | |
| `POST /api/admin/users` | `user:create` | A U | 상승 방지(역할, 계정 범위) |
| `PUT /api/admin/users/{user}` | `user:edit` | A U | 상승 방지 |
| `DELETE /api/admin/users/{user}` | `user:delete` | A U | 대상 역할, 자기 자신 불가 |
| `PUT`·`DELETE /api/admin/users/{user}/permissions/{repo}` | `user:edit` | A U | 상승 방지 |
| `GET /api/admin/users/{user}/tokens` | `user:read` | A U | |
| `POST /api/admin/users/{user}/tokens` | `user:edit` | A U | 대상 역할, 요청 스코프 ⊆ 내 스코프 |
| `DELETE /api/admin/users/{user}/tokens/{id}` | `user:edit` | A U | 대상 역할 |
| `POST /api/admin/tokens` (자기 토큰) | 없음 | 로그인한 누구나 | 요청 스코프 ⊆ 내 스코프 |
| `POST /api/admin/login`, `logout`, `GET /api/admin/me` | `admin` | A | 콘솔 |
| `POST /api/console/ticket`, `GET /api/console/ws` | `admin` | A | 콘솔 |
| `GET /api/account` | 없음 | 로그인한 누구나 | 자기 계정, 토큰도 |
| `PUT /api/account`, `POST /api/account/password`, `DELETE /api/account/tokens` | 토큰 불가 | 로그인한 누구나 | 비밀번호·콘솔 세션만 |
| `GET /api/account/options`, `POST /api/account/password-reset/{request,check,confirm}`, `GET`·`POST /api/setup` | 없음 | 로그인 없이 | 4장 |

관리 API 밖: `GET /metrics`(익명 허용이 꺼진 경우)는 `admin` 소유자의 아무 토큰이나 비밀번호, 또는 `system:read`를 가진
`system_manager`가 읽어요(아무 스코프도 없는 토큰은 안 돼요). Cargo의 publish·yank·owner에서 크레이트 소유자 규칙을
건너뛰는 것은 `admin` 역할뿐이고, 토큰이면 `admin` 스코프도 있어야 해요. hosted Cargo 저장소의 파일을 직접 지우는 것도 같아요.
파일 삭제(`DELETE /repository/…`, 관리 API의 파일 삭제·정리·반입)는 소유자를 보지 않고 저장소 쓰기 권한으로 해요.

**정한 것**

* 이름은 `read`, `user:create`처럼 써요. 스토리지 관리 스코프는 대상 API가 없어서 두지 않고, 내 계정 스코프(내 정보 읽기,
  비밀번호 바꾸기)도 두지 않아요.
* 권한은 독립 플래그 여러 개가 아니라 역할 하나예요.
* `user_manager`가 다른 사용자의 역할(`admin` 포함)과 비밀번호를 바꿀 때는 위의 상승 방지를 거쳐요.
* `system_manager`는 저장소와 설정을 맡는 역할이라 서버 설정 바꾸기로
  `system:edit`(네트워크 모드, 룰 다시 읽기, 번들, GC)를 줘요.
* 저장소별 권한에 `Edit`(그 저장소의 설정 바꾸기)는 두지 않아요. 설정 권한은 역할에서 와요.

### 3.8 Skill (`skill` 포맷)

에이전트 skill(`SKILL.md`와 딸린 파일이 든 폴더)을 버전별 패키지로 보관해요. 코드는 `goatgan-formats`의 `skill.rs`, 룰셋은
`formats/skill.yaml`이에요. 에이전트는 저장소별 MCP 서버(13.6)로 읽어요.

```
<이름>/<버전>/<이름>-<버전>.zip       skill 폴더를 zip으로
<이름>/<버전>/<이름>-<버전>.tar.gz    같은 내용의 tar.gz
```

* **종류**: hosted와 group만 있어요. proxy로 만들면 400이에요(`Format::proxyable`).
* **패키지 검사**(`validate_upload`): `SKILL.md`가 압축 파일의 맨 위나, 모든 파일이 든 최상위 폴더 하나 바로 아래에 있어야 해요.
  `SKILL.md`는 `---` 줄 사이의 YAML 앞머리로 시작하고 `name`, `description`이 있어야 해요. `name`은 소문자·숫자·하이픈(64자 이하)이고
  경로의 `<이름>`과 같아요. `..`·절대 경로는 거부해요. `__MACOSX/`, `._*`, `.DS_Store`는 없는 것으로 봐요. 패키지는 16 MiB, 파일 1000개,
  푼 크기 64 MiB까지예요.
* **버전**: semver(`1.2.0`, `2.0.0-beta.1`)만 받아요. 앞머리의 `version`(없으면 `metadata.version`)이 있으면 경로의 `<버전>`과 같아야 해요.
  같은 버전은 다시 올릴 수 없어요(`redeploy: deny`, 409). 한 버전에는 패키지 하나만 둬서, zip이 있는 버전에 tar.gz를 올려도 409예요
  (`Format::exclusive_with`).
* **최신 버전**: semver 순서로 정식 버전 중 가장 높은 것, 정식이 없으면 시험판 중 가장 높은 것이에요(`project::latest`).
* **색인**: 패키지가 그 버전을 설명해요. `SKILL.md`의 `description`·`license`가 프로젝트 정보가 돼서 둘러보기와 검색에 나와요.
* **group**: 병합하지 않아요. 같은 이름이면 앞 멤버의 skill이에요.
* **콘솔 올리기**: `POST /api/admin/uploads`가 `SKILL.md`가 든 zip·tar.gz를 `{ type: "skill", name, version, description, error }`로
  알려 줘요. `POST /api/admin/uploads/{id}/register`에 `{ repo, as: "skill", version? }`을 보내면 위 경로에 저장해요. 앞머리에 버전이 없으면
  `version`이 필요하고, 있으면 같아야 해요.

### 3.9 PyPI (`pypi` 포맷)

Python 패키지 인덱스예요. pip·uv가 읽는 simple API(PEP 503 HTML, PEP 691 JSON)와 `twine upload`가 쓰는 업로드 API를 지원해요.
코드는 `goatgan-formats`의 `pypi.rs`와 `pypi/`(PEP 440 버전 `pep440.rs`, 배포 파일 `dist.rs`, 색인 문서 `simple.rs`, 업로드 폼
`multipart.rs`), 룰셋은 `formats/pypi.yaml`이에요.

```
simple/index.json                            프로젝트 목록 (PEP 691 JSON)
simple/<프로젝트>/index.json                 프로젝트의 파일 목록 (PEP 691 JSON)
packages/<프로젝트>/<버전>/<파일>            hosted에 올린 wheel·sdist. wheel 옆에 <파일>.metadata
packages/<프로젝트>/<aa>/<bb>/<해시>/<파일>  files.pythonhosted.org에서 받은 파일
packages/<프로젝트>/~/<경로>                 upstream 루트 아래에서 받은 파일
```

`<프로젝트>`는 PEP 503 정규화 이름(소문자, `-`·`_`·`.` 연속은 `-` 하나)이에요.

| 요청 경로 (`/repository/{repo}/` 아래) | 처리 |
|---|---|
| `GET simple/`, `GET simple/<이름>/` | 포맷이 답해요(`intercept`). 저장된 문서를 일반 흐름(proxy·group 포함)으로 읽어 `Accept`(또는 `?format=`)에 따라 PEP 691 JSON(`application/vnd.pypi.simple.v1+json`)이나 PEP 503 HTML로 내줘요. 이름은 정규화해서 찾아요 |
| `GET packages/…` | 일반 흐름. 파일과 `.metadata`(PEP 658)는 영구 캐시 |
| `POST /` (또는 `POST legacy`) | `twine upload`·`uv publish`의 업로드(`:action=file_upload`, multipart). hosted만 받아요 |
| `PUT packages/…`, `PUT simple/…` | 405. 업로드 API나 콘솔 올리기로 올려요 |
| `DELETE packages/…` | 일반 흐름. `on_changed`가 색인에서 그 파일을 빼고 `.metadata`도 지워요. 마지막 파일이면 프로젝트 목록에서도 빼요 |

* **문서 저장 형태**: 두 문서 모두 PEP 691 JSON이에요. 파일 `url`이 스킴 없는 경로면 저장소 안 경로라서, 내줄 때
  `{요청 주소}/repository/{repo}/` 뒤에 붙여요. HTML에는 `#sha256=`, `data-requires-python`, `data-core-metadata`
  (`data-dist-info-metadata`도), `data-yanked`를 넣어요. hosted가 만든 문서의 `_info`(요약·라이선스·홈페이지)는 둘러보기용이라 내줄 때 빼요.
* **업로드**: 본문은 스풀 파일에서 직접 읽어요(필드는 4 MiB까지, 파일은 임시 파일로). 파일 이름은 wheel
  (`이름-버전(-빌드)?-py-abi-플랫폼.whl`)이나 sdist(`이름-버전.tar.gz`, `.zip`)여야 하고, 안의 `METADATA`(wheel)·`PKG-INFO`(sdist)의
  `Name`·`Version`이 파일 이름, 폼의 `name`·`version`과 같아야 해요(정규화해서 비교). `sha256_digest`를 보내면 맞춰 봐요. 같은 파일은
  다시 올릴 수 없어요(409, 본문 `File already exists`). wheel은 `METADATA`를 `<파일>.metadata`로 함께 저장하고
  색인에 `core-metadata` 해시를 적어서, 설치 도구가 wheel을 받지 않고 의존성을 읽어요. 저장 경로의 버전은 PEP 440 정규형이에요.
* **인증**: 토큰은 Basic의 비밀번호로 보내고 사용자 이름은 `__token__`이에요(Python 도구의 관례). 소유자 이름이나 빈 이름도 돼요(11.5).
* **proxy**: 기본 upstream은 `https://pypi.org/simple/`이에요. `simple/<이름>/index.json`은 upstream의 `<이름>/`을 JSON 우선
  `Accept`로 받아요. HTML만 주는 인덱스도 받아서 JSON으로 바꿔요. 캐시하기 전에(`Format::adopt`) 파일 주소를 바꿔요:
  `https://files.pythonhosted.org/packages/…`는 `packages/<이름>/…`, upstream 루트(upstream URL에서 끝의 `simple/`을 뺀 주소) 아래는
  `packages/<이름>/~/…`예요. 그래서 파일도 이 서버를 거쳐 받고, 받을 때는 경로에서 원래 주소를 되살려요. 다른 호스트의 절대 주소는
  그대로 둬서 클라이언트가 직접 받아요. 프로젝트 목록(`simple/`)은 upstream 것을 그대로 받아 1시간 캐시해요.
* **group**: `pypi-simple` 병합이에요. 파일은 이름으로, 프로젝트 목록은 정규화 이름으로 합치고 앞 멤버가 이겨요. hosted 멤버에 그
  프로젝트가 있으면 뒤의 proxy 멤버는 묻지 않아서(3.1) 사내 패키지와 같은 이름의 공개 패키지가 섞이지 않아요.
* **줄이기**: 문서의 파일 중 `packages/<이름>/` 아래에 없는 것을 빼요(`listed_files`/`prune`, 오프라인 proxy와 hosted).
* **버전**: PEP 440 순서예요(`pep440::compare`). `a`·`b`·`rc`·`dev`는 시험판이에요.
* **색인**: 받은 파일마다 그 버전이 프로젝트에 올라요. hosted는 가장 높은 버전의 `Summary`·`License-Expression`(없으면 `License`
  첫 줄)·`Home-page`(없으면 `Project-URL`의 Homepage)가 프로젝트 정보예요.
* **콘솔 올리기**: `POST /api/admin/uploads`가 wheel·sdist를 파일 이름으로 알아보고 `{ type: "pypi", name, version, summary, error }`로
  알려 줘요. `register`에 `{ repo, as: "pypi" }`를 보내면 업로드 API와 같은 검사로 저장해요. sdist처럼 이름 지었지만 `PKG-INFO`가 없는
  zip·tar.gz는 일반 저장소 묶음이에요.

### 3.10 Go 모듈 (`go` 포맷)

`GOPROXY`가 가리키는 모듈 프록시 프로토콜과, 그 아래 `sumdb/`의 체크섬 DB 프록시를 지원해요. 코드는 `goatgan-formats`의 `go.rs`,
룰셋은 `formats/go.yaml`이에요.

```
<모듈>/@v/list                       태그 버전 목록 (한 줄에 하나)
<모듈>/@latest                       최신 버전의 .info
<모듈>/@v/<버전>.info|.mod|.zip      버전 하나의 정보 JSON, go.mod, 모듈 zip
<모듈>/@v/<질의>.info                브랜치·커밋 질의 (proxy만, upstream이 풀어 줘요)
sumdb/<이름>/supported|latest|lookup/…|tile/…   체크섬 DB (proxy만)
```

모듈 경로와 버전은 go 명령이 요청하는 그대로 이스케이프해서 저장해요(대문자는 `!`와 소문자, `github.com/!azure/…`).

* **버전**: `v1.2.3`, `v1.2.3-rc.1`, `v2.0.0+incompatible` 같은 정규 semver예요. 순서는 semver이고, pseudo-version
  (`v0.0.0-20260101000000-abcdef123456`)은 커밋을 가리켜서 `@v/list`에 넣지 않아요.
* **업로드**: hosted에 `PUT <모듈>/@v/<버전>.zip`으로 모듈 zip만 올려요(포맷이 받아요, `intercept`). 검사는 이래요.
  * zip은 500 MiB, 푼 크기도 500 MiB까지예요. 모든 파일이 `<모듈>@<버전>/` 아래에 있고 `.`·`..` 경로가 없어야 해요.
  * 경로의 모듈·버전이 zip과 같아야 해요. 모듈 경로는 go 명령 규칙(첫 요소는 점이 든 소문자 호스트 이름)을 따라요.
  * `go.mod`가 있으면 `module` 줄이 모듈 경로와 같아야 해요. 없으면 서버가 `module <경로>`로 만들어요.
  * 메이저 버전: v2 이상은 경로가 `/vN`(gopkg.in은 `.vN`)으로 끝나야 해요. `+incompatible`은 `go.mod`가 없는 v2 이상만 돼요.
  * 같은 버전은 다시 올릴 수 없어요(409).

  저장한 뒤 서버가 `.mod`, `.info`(`Version`, 올린 때 `Time`), `@v/list`, `@latest`를 써요. 이 네 경로에 직접 `PUT`하면 405예요.
  `@latest`는 가장 높은 정식 버전, 없으면 가장 높은 시험판, 그것도 없으면 가장 높은 pseudo-version이에요.
* **지우기**: `.zip`을 지우면 `on_changed`가 그 버전의 `.mod`·`.info`도 지우고 목록과 `@latest`를 다시 만들어요. 버전이 남지 않으면 둘 다 지워요.
* **proxy**: 기본 upstream은 `https://proxy.golang.org/`이고 경로가 그대로 같아요. 버전 파일은 영구 캐시, 목록·`@latest`·질의는 10분이에요.
  upstream의 410은 404처럼 "없음"으로 답해서 go 명령이 `GOPROXY`의 다음 항목으로 넘어가요. 체크섬 DB(`sumdb/sum.golang.org/…`)도 upstream을
  거쳐 받아요: `lookup`·`tile`은 영구, `latest`는 10분, `supported`는 하루 캐시예요. 그래서 망 안에서도 미리 받아 둔 모듈은 체크섬을 확인해요.
  hosted에는 체크섬 DB가 없어서 사내 모듈은 `GONOSUMDB`에 넣어요(`GOPRIVATE`는 이 저장소도 거치지 않게 해요).
* **group**: `@v/list`는 `go-list`(버전 합집합), `@latest`는 `go-latest`(정식 버전 우선, 높은 버전)로 합쳐요. hosted 멤버에 그 모듈이
  있으면 뒤의 proxy 멤버는 묻지 않아요(3.1).
* **색인**: 버전의 `.info`·`.mod`·`.zip`이 그 버전의 파일이에요. 프로젝트 이름은 모듈 경로(이스케이프를 푼 것)예요.
* **인증**: go 명령은 `~/.netrc`(Windows `%USERPROFILE%\_netrc`)의 계정으로 Basic 인증을 보내요. 비밀번호에 토큰을 넣어요.
  go 명령은 HTTPS 주소에만 계정을 보내서(`GOPROXY`의 `user:pass@`도 HTTP면 거부해요), 비공개 저장소는 TLS(8.2)로 열어야 해요.
* **콘솔 올리기**: `POST /api/admin/uploads`가 모든 파일이 `<모듈>@<버전>/` 아래인 zip을 `{ type: "go", module, version, error }`로 알려 줘요.
  `register`에 `{ repo, as: "go" }`를 보내면 업로드와 같은 검사로 저장해요.

### 3.11 Helm 차트 (`helm` 포맷)

`helm repo add`로 더하는 차트 저장소(`index.yaml`과 차트 tgz)예요. 코드는 `goatgan-formats`의 `helm.rs`, 룰셋은 `formats/helm.yaml`이에요.
OCI 방식(`helm push oci://…`)은 docker 저장소(3.6)가 받아요.

```
index.yaml                       차트 색인
charts/<이름>-<버전>.tgz          hosted에 올린 차트 (옆에 .prov)
~/<경로>                         proxy: upstream 주소 아래의 차트
ext/<호스트>/<경로>               proxy: upstream 색인이 가리키는 다른 https 호스트의 차트
```

* **색인의 차트 주소**: 저장한 `index.yaml`의 `urls`는 저장소 기준 상대 경로예요. Helm이 저장소 주소에 이어 붙여 받아요.
* **업로드**: hosted만 받아요.
  * `PUT charts/<이름>-<버전>.tgz`: 차트 안 `<차트>/Chart.yaml`의 `name`·`version`(semver)이 경로와 같아야 해요(`validate_upload`).
  * `POST api/charts`: 본문이 차트 tgz이거나 그 파일 하나가 든 multipart 폼이에요(curl `--data-binary`, `helm cm-push`).
    경로는 `Chart.yaml`로 정해요. 성공하면 201 `{"saved":true}`, 같은 버전이면 409 `{"error":…}`예요.
  * 같은 버전은 다시 올릴 수 없어요. `.prov`(서명)는 `PUT charts/<파일>.tgz.prov`로 따로 올려요.
* **hosted 색인**: 차트를 저장하거나 지우면 `on_changed`가 그 차트의 항목만 고쳐요. 항목은 `Chart.yaml` 전체에 `urls`,
  `digest`(sha256), `created`를 더한 것이고 버전은 높은 것부터예요. 차트를 지우면 `.prov`도 지워요. 차트가 없는 hosted 저장소도
  빈 `index.yaml`을 줘서 `helm repo add`가 돼요.
* **proxy**: 기본 upstream이 없어요(차트 저장소마다 주소가 달라요). upstream URL은 `index.yaml`이 있는 저장소 주소예요.
  `index.yaml`을 캐시하기 전에(`Format::adopt`) 차트 주소를 바꿔요: upstream 주소 아래는 `~/<경로>`, 다른 호스트의 https 주소는
  `ext/<호스트>/<경로>`(GitHub 릴리스 같은 곳)예요. 그래서 차트도 이 서버를 거쳐 받고 영구 캐시해요. `ext/` 요청은 캐시된 색인이 그 경로를
  나열할 때만 받아서, 아무 호스트나 대신 받아 주지 않아요. 쿼리가 붙은 주소와 다른 호스트의 http 주소는 그대로 둬요.
* **group**: `helm-index`로 차트 이름별 버전을 합쳐요. 같은 버전은 앞 멤버 것이에요. hosted 멤버에 있는 차트 이름(주소가 `charts/`)은
  그 멤버의 항목만 남기고, 그 이름의 차트 파일도 proxy 멤버에게 묻지 않아요(3.1). 사내 차트와 같은 이름의 공개 차트가 섞이지 않아요.
* **줄이기**: 색인의 상대 주소 중 이 저장소에 없는 파일의 항목을 빼요(hosted와 오프라인 proxy).
* **버전·색인**: semver 순서예요. 차트 tgz가 그 버전의 파일이고, `Chart.yaml`의 `description`, `home`, `annotations`의
  `artifacthub.io/license`가 프로젝트 정보예요.
* **인증**: `helm repo add --username <사용자> --password <토큰>`이에요.
* **콘솔 올리기**: `POST /api/admin/uploads`가 `<차트>/Chart.yaml`이 든 tar.gz를 `{ type: "helm", name, version, description, error }`로
  알려 줘요. `register`에 `{ repo, as: "helm" }`을 보내면 `POST api/charts`와 같은 검사로 저장해요.

### 3.12 MCP 서버 카탈로그 (`mcp-registry` 포맷)

사내에서 쓰도록 승인한 MCP 서버의 `server.json`을 모아 두고, MCP 레지스트리 API(`v0.1`)의 읽기 부분으로 내주는 저장소예요.
레지스트리 API를 읽는 도구는 이 저장소 주소를 레지스트리 주소로 써요. 코드는 `goatgan-formats`의 `mcp_registry.rs`, 룰셋은
`formats/mcp-registry.yaml`이에요. hosted와 group만 있고 proxy는 없어요(`proxyable() = false`). 외부 레지스트리의 서버는
`server.json`을 받아 검토한 뒤 올리거나 반입 번들로 들여와요.

```
servers/<namespace>/<name>/<version>/server.json   서버 한 버전
index.json                                         카탈로그 (서버가 써요)
```

* **server.json 검사**(`validate_upload`): `name`은 `<namespace>/<name>`(3~200자, namespace는 영문·숫자·`.`·`-`, 이름은 `_`도),
  `description` 1~100자, `title`은 있으면 1~100자예요. `version`은 한 릴리스예요: 영문·숫자·`.`·`_`·`+`·`-`, 255자 이하이고
  `latest`와 범위(`^1.2`, `1.x` 같은 것)는 받지 않아요. `packages[]`는 `registryType`·`identifier`·`transport.type`
  (stdio, streamable-http, sse)이 있어야 하고 `version`이 `latest`면 안 돼요. `remotes[]`는 `type`(streamable-http, sse)과
  http(s) `url`이 있어야 해요. 그 밖의 필드는 그대로 둬요. 경로의 이름·버전이 파일과 같아야 해요.
* **올리기**: hosted에 `PUT servers/<이름>/<버전>/server.json`이나 콘솔 올리기로 넣어요. 같은 버전을 다른 내용으로 다시 올리면 409예요.
  레지스트리의 `POST v0.1/publish`는 두지 않아요. 그 인증은 GitHub·DNS 소유 확인이라 저장소 토큰과 맞지 않아요.
* **카탈로그**: `server.json`이 바뀌면 `on_changed`가 `index.json`의 그 버전 항목을 고쳐요. 항목은
  `{ server, _meta: { "io.modelcontextprotocol.registry/official": { status, publishedAt, updatedAt, isLatest } } }`이고
  `status`는 `active`예요. `isLatest`는 두 버전이 모두 semver면 semver 순서로, 아니면 늦게 올린 것으로 정해요.
* **읽기 API**(`intercept`, `v0.1/`과 `v0/` 아래 GET):
  * `servers?cursor=&limit=&search=&version=&updated_since=`: 모든 버전을 이름, 버전 문자열 순으로 줘요.
    `version=latest`는 최신만, `search`는 이름의 부분 문자열(대소문자 무시), `updated_since`는 RFC 3339 시각이에요.
    `limit`은 기본 30, 최대 100이고 그 밖이면 400이에요. 응답은 `{ servers, metadata: { count, nextCursor } }`이고
    `nextCursor`는 다음 쪽이 있을 때만 있어요.
  * `servers/<이름>/versions`: 그 서버의 버전을 올린 시각이 늦은 것부터. `servers/<이름>/versions/<버전|latest>`: 한 버전.
    이름의 `/`는 `%2F`로 보내요. 없으면 404 `{"error":"Server not found"}`예요.
  * 다른 메서드는 405예요. 읽기 권한은 저장소 읽기와 같아요.
* **group**: `mcp-catalog`로 카탈로그를 합쳐요. 서버 이름은 그 이름이 있는 첫 멤버의 것이고 그 멤버의 버전만 보여요.
* **색인**: 프로젝트 키는 서버 이름이에요. `description`과 `websiteUrl`(없으면 `repository.url`)이 프로젝트 정보예요.
* **연결 설정**: 둘러보기의 서버 화면이 그 버전의 `server.json`으로 `.mcp.json`과 `claude mcp add` 명령을 만들어요.
  `remotes`가 있으면 그 주소(http, sse)를, 없으면 stdio 패키지를 실행하는 명령(npm `npx`, pypi `uvx`, oci `docker run`,
  nuget `dnx`)을 써요. 환경 변수와 헤더 값은 `<이름>` 자리표시자예요.
* **콘솔 올리기**: `POST /api/admin/uploads`가 `server.json`으로 보이는 JSON 파일(`name`에 `/`가 있고 `packages`, `remotes`,
  MCP `$schema` 중 하나가 있음)을 `{ type: "mcp", name, version, description, error }`로 알려 줘요.
  `register`에 `{ repo, as: "mcp" }`를 보내면 `PUT`과 같은 검사로 저장해요.
* skill 저장소의 MCP 서버(3.8)와는 따로예요. 카탈로그는 다른 MCP 서버를 찾는 목록이고, skill 저장소는 그 자체가 MCP 서버예요.

## 4. 계정

admin이 아닌 사용자도 쓰는 계정 REST와 작은 화면이에요. 관리 콘솔은 `admin` 전용이에요.
역할, 관리 스코프, 토큰 권한은 3장 "권한"에 있어요.

코드는 `src/account/`(화면·경로·SMTP), `src/ops/account.rs`(검증·감사·이벤트), `src/db/account.rs`예요.
쓰는 테이블은 `users`의 `display_name`·`email`과 `password_resets`예요(7장).

### 4.1 경로

| 경로 | 인증 | 하는 일 |
|---|---|---|
| `GET /account`, `/password-reset` | 없음 | 화면. `/setup`은 콘솔(`/console/`)로 보내요 |
| `GET /api/account/options` | 없음 | `{ passwordRules, passwordReset }` |
| `GET /api/account` | 아무 인증(토큰도) | `{ username, role, displayName, email }` |
| `PUT /api/account` | 비밀번호·세션 | `{ displayName?, email?, currentPassword? }`. 빠진 칸은 그대로, `""`는 지움. 이메일을 바꾸려면 `currentPassword`가 필요해요 |
| `POST /api/account/password` | 비밀번호·세션 | `{ currentPassword, newPassword }` → 204 |
| `DELETE /api/account/tokens` | 비밀번호·세션 | 내 토큰을 모두 폐기 → `{ revoked }` |
| `POST /api/account/password-reset/request` | 없음 | `{ email }` → 202 |
| `POST /api/account/password-reset/check` | 없음 | `{ token }` → 204 또는 404 |
| `POST /api/account/password-reset/confirm` | 없음 | `{ token, password }` → 204, 400(규칙), 404 |
| `GET /api/setup` | 없음 | `{ open }`: 첫 관리자를 아직 만들어야 하는지 |
| `POST /api/setup` | 없음 | `{ setupCode, username, password, displayName?, email? }` → 201, 틀린 코드 403, 닫혔으면 404 |

* 로그인 없이 받는 POST 네 개는 `X-Requested-With: goatgan`이 있어야 해요(없으면 403). 다른 출처의 페이지가 방문자의 브라우저로
  관리자를 만들거나 메일을 보내게 하지 못해요. npm 로그인 화면도 같은 방법을 써요.
* 브라우저는 캐시한 Basic 인증을 다른 사이트의 요청에도 붙여요. 그래서 Basic으로 오는 바꾸기 요청은
  `Sec-Fetch-Site`(없으면 `Origin`)가 다른 출처를 가리키면 403이에요. 브라우저가 아닌 클라이언트는 둘 다 보내지 않아요.

### 4.2 계정 정보

* 사용자마다 표시 이름(100자까지)과 이메일이 있어요. 둘 다 비어 있어도 돼요. 이메일은 대소문자를 빼고 계정 하나에만 쓸 수
  있어요(409). 소유를 확인하는 메일은 보내지 않아요.
* 계정을 관리하는 쪽(`admin`, `user_manager`, 그 계정에 닿는 `user:create`·`user:edit` 토큰. 3장 "권한")은
  `POST·PUT /api/admin/users`와 콘솔 명령 `users.create`·`users.update`에 `displayName`·`email`을 넣어요.
  콘솔 `users` 주제에도 두 값이 있어요. 콘솔 화면에는 두 값을 고치는 칸이 없어요.
* **내 계정을 바꾸는 동작**은 비밀번호(Basic)나 콘솔 세션만 돼요. API 토큰은 스코프가 `admin`이어도 403이에요(`Principal.scopes`가
  있으면 거절). 관리 API·콘솔 명령으로 **자기 자신**의 비밀번호·이메일·표시 이름을 바꾸는 것도 같아요.
  다른 사용자는 `user:edit`가 있고 그 계정에 닿는 토큰으로 바꿔요(3장 "권한").
  그래서 새어 나간 토큰이 주인의 비밀번호·이메일을 바꾸거나 토큰을 한꺼번에 폐기하지 못해요.
  * 다만 `user:edit`(또는 `admin`) 토큰은 관리 API로 주인의 다른 토큰을 하나씩 폐기할 수 있어요. 비밀번호는 그대로라 주인이
    다시 발급해요.
  * 로그인한 사용자는 이메일 중복(409)으로 어떤 주소가 등록돼 있는지 알 수 있어요.
* `POST /api/account/password`는 세션이어도 현재 비밀번호를 다시 받아요. 틀리면 403이고 로그인과 같은 실패 스로틀링에 걸려요.
  관리 API·콘솔 명령으로 `admin` 세션이 자기 비밀번호·이메일을 바꿀 때는 현재 비밀번호를 묻지 않아요.
* 비밀번호가 바뀌면(누가 바꾸든) 그 사용자의 콘솔 세션·연결과 열린 재설정 링크가 한 트랜잭션에서 끝나요. API 토큰은 그대로예요.
  비밀번호로 받은 Docker의 5분 토큰은 만료까지 남아요. 토큰까지 끊으려면 "내 토큰 모두 폐기"를 해요.
* 감사 기록: `user.profile`(대상 `사용자: 바뀐 칸`, 값은 적지 않아요), `user.password`, `user.password.reset`,
  `token.revokeAll`(`사용자: 개수`).

### 4.3 비밀번호 규칙

`security.passwordRules`로 정해요.

| 키 | 기본 | 뜻 |
|---|---|---|
| `minLength` | `8` | 최소 길이. 바이트가 아니라 글자 수예요 |
| `requireUppercase` | `false` | 대문자 필요 |
| `requireLowercase` | `false` | 소문자 필요 |
| `requireNumber` | `false` | 숫자 필요 |
| `requireSymbol` | `false` | 기호(ASCII 문장 부호) 필요 |

* 관리자의 사용자 만들기·비밀번호 바꾸기, 내 비밀번호 바꾸기, 재설정, 첫 관리자 만들기가 모두 `ops::account::check_password`로 확인해요.
* 규칙은 화면이 아니라 서버에서 확인해요. 화면은 `GET /api/account/options`의 `passwordRules`로 안내만 해요.
* 이미 있는 비밀번호는 로그인할 때 확인하지 않아요. 규칙은 비밀번호를 정할 때만 적용돼요.

### 4.4 비밀번호 재설정 메일

* `email`(SMTP) 설정과 `server.baseUrl`이 모두 있을 때만 켜져요. 없으면 요청이 404이고, 화면이 관리자에게 부탁하라고 알려요.
  그때는 관리자가 비밀번호를 바꿔요. 망분리 환경처럼 SMTP가 없으면 `email`을 빼 두면 돼요.
  `email`만 있고 `baseUrl`이 없으면 시작할 때 경고해요.
* 메일의 링크는 `{baseUrl}/password-reset#token=…`이고, 요청의 `Host`·`X-Forwarded-Host`는 쓰지 않아요.
* 요청의 응답은 계정이 있든 없든 같은 `202`이고, 계정 조회와 메일 보내기는 응답한 뒤에 해요. 그래서 걸리는 시간으로도 계정이
  있는지 알 수 없어요. 메일 보내기가 실패하면 서버 로그에만 남아요.
* 토큰은 32바이트 난수이고 DB에는 SHA-256만 둬요. 30분 동안 한 번만 쓸 수 있어요.
  * 쓰는 순간 행을 지우는 것과 비밀번호 바꾸기가 한 트랜잭션이라, 동시에 와도 한 요청만 성공해요.
  * 규칙에 맞지 않는 비밀번호는 링크를 쓰지 않아요.
  * 이메일이 바뀌어도 링크가 끝나요.
  * 토큰은 URL의 `#` 뒤와 요청 본문으로만 다녀서 접근 로그에 남지 않아요.
* 요청 제한(15분 창, 메모리):
  * 클라이언트 주소마다 10번이에요. 넘으면 `429` + `Retry-After`예요.
  * 받는 주소마다 메일 3통이에요. 넘으면 응답은 같은 202이고 보내지 않아요. 남의 주소로 세 번 요청하면 그 창에서는 주인의
    요청도 메일이 가지 않아요.
  * 클라이언트 주소는 로그인 스로틀링과 같아요. 리버스 프록시 뒤라면 `server.trustedProxies`를 적어야 사람마다 따로 세요.
    IPv6는 /64를 한 클라이언트로 세요.
  * 세는 표(2만 칸)가 가득 차면 창이 지날 때까지 모두 429예요. 많은 주소를 가진 공격자를 상대로는 닫히는 쪽을 골랐어요.
* SMTP는 `lettre`(rustls, aws-lc-rs, OS 인증서 저장소)를 써요. 사내 CA로 서명한 인증서는 OS 저장소에 넣으면 돼요.

| `email` 키 | 뜻 |
|---|---|
| `host` | SMTP 서버 |
| `port` | 기본은 암호화 방식에 따라 587(`starttls`), 465(`tls`), 25(`none`) |
| `encryption` | `starttls`(기본, 서버가 지원해야 해요), `tls`, `none` |
| `username`, `password` | 비어 있으면 인증하지 않아요 |
| `from`, `replyTo` | 보내는 사람, 답장 주소 |

### 4.5 첫 관리자 설정 (콘솔 첫 화면, `goatgan setup`)

* 사용자가 한 명도 없으면 서버는 아무도 만들지 않고, 1회용 설정 코드를 데이터 폴더의 `setup.code`(유닉스는 0600)와
  시작 로그에 남겨요.
* 관리자가 생기기 전에는 초기 설정에 필요한 것만 답해요(`account::setup::gate`). 콘솔 화면과 그 정적 파일, `/health`,
  `/api/setup`, 로그인·계정 옵션 API 말고는 모두 `503`이에요. 저장소, 둘러보기, 관리 API는 관리자를 만든 뒤에 열려요.
* 콘솔(`/console/`)은 `GET /api/setup`이 `{ "open": true }`이면 로그인 대신 "첫 관리자 만들기" 화면을 보여요.
  아이디, 비밀번호(두 번)를 받고, 펼치면 서버 주소(`baseUrl`)와 듣는 주소(`listen`)도 함께 정해요(8.2).
  만들면 같은 아이디로 바로 로그인해서 개요 화면으로 가요. 주소를 바꿨으면 새 주소의 콘솔로 옮겨 가요.
  * **서버 PC에서 열면 코드가 필요 없어요.** 접속한 주소가 루프백이고, `Host`가 `localhost`나 루프백 IP이고,
    프록시 헤더(`Forwarded`, `X-Forwarded-For`, `X-Forwarded-Host`, `X-Real-IP`)가 없을 때예요. `GET /api/setup`의
    `codeRequired`가 `false`이면 화면이 코드 칸을 숨겨요. 리버스 프록시를 거친 요청은 같은 PC에서 왔어도 코드를 받아요.
    전달 헤더를 붙이지 않는 같은 PC의 프록시(헤더 설정 없는 `proxy_pass`, TCP 전달)는 구별할 수 없어서, 그 주소를
    `server.trustedProxies`에 적어야 해요. 상대 주소가 그 목록에 있으면 코드를 받아요.
    서버 PC의 다른 로컬 사용자도 코드 없이 만들 수 있으니, 여러 사람이 쓰는 PC에서는 사용자를 먼저 만들어 두세요(`goatgan setup`).
  * 다른 PC에서 열면 설정 코드가 있어야 만들 수 있어서, 포트가 열려 있어도 서버 파일이나 로그를 못 보는 사람은 관리자가 될 수 없어요.
    틀린 코드는 로그인 실패처럼 클라이언트 주소마다 세서 늦춰요(`429` + `Retry-After`).
  * 주소 값이 틀리면 관리자를 만들기 전에 `400`으로 답해요. 관리자를 만든 뒤 새 포트를 열지 못하면 관리자는 그대로 두고
    응답의 `endpointError`로 알려요.
  * 다시 시작해도 쓰지 않은 코드는 그대로예요. 관리자를 만들면 파일을 지우고, 그 뒤로는 시작할 때 코드를 만들지 않아요.
  * 서버의 `/`는 사용자가 없으면 콘솔로 보내서 첫 화면이 바로 이 단계예요.
* **터미널에서**: `goatgan setup [--username admin] [--password-stdin] [--listen ADDR] [--base-url URL]`이 같은 일을 해요.
  비밀번호는 두 번 묻거나 표준 입력에서 읽어요. 사용자가 이미 있으면 거부해요. 서버가 실행 중이어도 되고, 그때 관리자는
  바로 로그인할 수 있지만 바꾼 주소는 다음 시작부터 써요. 설정 파일을 읽어야 해서 서비스로 설치한 서버에서는 root나 관리자 권한이
  필요해요.
* `GOATGAN_ADMIN_PASSWORD`가 있으면 첫 시작에 그 값으로 `admin`을 만들고 코드는 만들지 않아요(무인 설치용).
  이 값도 `security.passwordRules`를 지켜야 하고, 어기면 서버가 시작하지 않아요.
* 비밀번호는 DB에만 있어요. 파일로 남기지 않아요.
* **비밀번호를 잊으면**: `goatgan reset-password <아이디> [--password-stdin]`이 새 비밀번호를 정해요. 관리 REST의 비밀번호 변경과 같은
  코드(`ops::account::change_password`)라 비밀번호 규칙을 지키고, 그 사용자의 콘솔 세션과 재설정 링크를 지우고, 감사 기록
  `user.password`(사용자 `cli`)를 남겨요. 서버가 실행 중이어도 돼요. 그 서버에 열린 그 사용자의 콘솔 연결은 20초 안에 닫혀요.
* 브라우저가 보낸 `POST /api/setup`은 `Origin`이 `server.baseUrl`, `localhost`, IP 주소 중 하나여야 해요(아니면 403).
  바깥 사이트가 DNS rebinding으로 이 서버를 같은 출처처럼 부르지 못하게 해요. 다른 호스트 이름으로 열려면 `server.baseUrl`을
  그 주소로 적어요.
* "사용자가 없을 때만 넣기"가 SQL 문장 하나라, 같은 코드로 동시에 여러 요청이 와도 한 명만 만들어져요. 그 뒤로 API는 404예요.

### 4.6 `security.*` 설정 요약

| 키 | 기본 | 설명 |
|---|---|---|
| `security.passwordRules.*` | 8자 이상만 | 4.3 |

## 5. 프로젝트, 검색, 배지, 둘러보기

| 기능 | 내용 |
|---|---|
| 프로젝트와 버전 | 저장된 파일에서 프로젝트(POM·package.json·Cargo.toml·nuspec의 이름, 설명, 라이선스)와 버전을 만들어요. 버전마다 종류(정식, 스냅샷, 알파, 베타, RC, 시험판)를 매겨요 |
| 검색 | 프로젝트·버전·파일 검색 API와 둘러보기 화면의 검색. 검색 언어로 글롭과 날짜 비교를 써요 |
| 배지 | `GET /badge/{repo}/{project}`가 최신 버전 SVG를 돌려줘요. README에 붙이는 용도예요 |
| 저장소 소개 페이지 | 저장소마다 Markdown 소개(`settings.page`). 둘러보기 화면에 보여요 |
| 읽기 전용 둘러보기 화면 | 사용자가 자기 권한으로 저장소·프로젝트·버전을 보고 클라이언트 설정을 복사해요. 관리 콘솔과 다른 화면(`/browse/`)이고, 바꾸는 동작은 없어요. 콘솔은 `admin`만 써요 |

코드는 `goatgan-formats`의 `project.rs`(색인 규칙), `src/service/projects.rs`(색인 갱신), `src/db/projects.rs`·`project_reads.rs`,
`src/search.rs`(검색 언어), `src/browse/`(REST·배지·화면)예요.

테스트는 `crates/goatgan-formats/tests/index.rs`(포맷별 색인), `src/search.rs`·`src/browse/markdown.rs`·`badge.rs`의 단위 테스트,
`tests/projects.rs`(배포·삭제·다시 색인·공개 범위·검색·배지·파일·화면)예요.

### 5.1 프로젝트와 버전

* **저장된 파일에서 만들어요.** 파일 하나가 쓰일 때마다(업로드, 반입, 번들 가져오기, proxy 캐시, OCI 연결) 포맷의
  `Format::index_file`이 그 파일이 어느 프로젝트·버전 것인지 알려주고, 서버가 `project_assets`로 이어요.
  파일이 지워지면(삭제, 폴더 삭제, 정리 정책, 저장소 삭제) 같은 트랜잭션에서 링크가 빠지고, 파일이 하나도 남지 않은 버전과
  프로젝트도 지워요.
* 색인은 파생 데이터라 실패해도 쓰기를 실패시키지 않고 로그만 남겨요. `Service::reindex_projects`가 저장소 하나를 처음부터
  다시 만들어요. `project_index_state`에 없는 저장소는 시작할 때 한 번 뒤에서 색인해요. 새로 만든 저장소는 비어 있으니 바로
  색인한 것으로 적어요.
* **프로젝트 키**(저장소 안에서 대소문자 없이 하나):

  | 포맷 | 키 |
  |---|---|
  | maven2 | `groupId:artifactId` |
  | npm | `@scope/이름` |
  | cargo | 크레이트 이름 |
  | NuGet | 패키지 id(저장 경로처럼 소문자) |
  | docker | 이미지 이름(`team/app`) |
  | raw, group | 프로젝트가 없어요. group은 자기 파일이 없어요 |

* **버전에 딸린 파일**: maven2는 버전 폴더의 아티팩트와 체크섬(스냅샷 빌드는 `1.0-SNAPSHOT` 하나로), npm 타르볼, `.crate`,
  `.nupkg`와 `.nuspec`, docker 태그예요. npm의 패키지 문서(`packument.json`)는 버전 없이 프로젝트에만 이어요.
  버전 없는 프로젝트(문서만 받은 npm proxy 패키지)는 목록·검색에 나오지 않아요.
* **설명·라이선스·홈페이지**는 설명 파일에서 읽어요.

  | 포맷 | 읽는 곳 |
  |---|---|
  | maven2 | POM의 `description`, 첫 `licenses/license/name`, `url`. 부모 POM은 읽지 않아요 |
  | npm | 패키지 문서의 `latest` 버전 |
  | cargo | `.crate` 안의 `Cargo.toml`(`homepage`가 없으면 `repository`) |
  | NuGet | `.nuspec`(`description`이 없으면 `summary`, `license`가 없으면 `licenseUrl`, `projectUrl`) |
  | docker | 없어요(config의 라벨을 읽지 않아요) |

  64 MiB보다 큰 설명 파일은 읽지 않아요. 설명 파일의 버전이 그 프로젝트의 "최신"일 때만 프로젝트 값을 바꿔요.
  그래서 옛 버전을 나중에 배포해도 설명이 되돌아가지 않아요.
* **버전 종류**는 버전 안의 단어(영문자 묶음)로 정해요.

  | 단어 | 종류(`release_type`) |
  |---|---|
  | `snapshot` | 스냅샷(`snapshot`) |
  | `alpha` | 알파(`alpha`) |
  | `beta` | 베타(`beta`) |
  | `rc`, `cr` | RC(`rc`) |
  | `dev`, `pre`, `preview`, `nightly`, `canary`, `next`, `m`, `milestone`, `ea`, `incubating`, `experimental` | 시험판(`pre`) |
  | 그 밖 | 정식(`stable`) |

  여럿이면 표의 위쪽 것이에요. 부분 문자열이 아니라 단어로 보니 `33.0.0-jre`, `3.19-alpine`은 정식, `1.0-RC1`은 RC,
  `5.0-M1`은 시험판이에요.
* **최신**은 포맷의 버전 순서(maven2 ComparableVersion, npm·cargo semver, NuGet)로 가장 높은 정식 버전, 없으면 가장 높은
  버전이에요. Docker 태그는 순서가 없어 가장 최근에 생긴 것이에요. `latestPreRelease`는 최신보다 높은 시험판 중 가장 높은 것이에요.
* 넣지 않은 것: 버전을 올린 사용자(publisher. 쓰기 경로가 사용자를 모르고, 반입·proxy에는 사용자가 없어요), 프로젝트 멤버와
  npm dist-tag 테이블(dist-tag는 패키지 문서에 그대로 둬요), 버전별 README.

### 5.2 검색

`GET /api/search?query=&text=&limit=&offset=`, 필드 목록은 `GET /api/search/fields`예요. 버전 하나가 결과 한 줄이고,
바뀐 시각이 최근인 순서예요.

* 문법: `or` < `and`(붙여 쓰면 and) < `not`, 괄호, `필드 연산자 값`.
  * 연산자는 `==` `!=` `~=`(글롭 `*` `?`) `!~`이고, 날짜 필드에만 `>` `>=` `<` `<=`를 써요.
  * 값은 따옴표(역슬래시 이스케이프)나 맨 단어예요. 글자는 대소문자 없이 비교해요.
  * 질의 하나는 토큰(필드, 연산자, 값, 괄호, `and` `or` `not`) 512개까지이고, 괄호와 `not`은 64겹까지 겹쳐요.
    `file` 비교는 버전마다 파일 목록을 훑는 하위 질의라서 한 질의에 8번까지예요.
* 필드(괄호 안은 별명):

  | 필드 | 별명 |
  |---|---|
  | `repository` | `repo` |
  | `format` | |
  | `project` | `key`, `project_key` |
  | `scope` | `group`, `groupid` |
  | `name` | `artifact`, `artifactid` |
  | `description`, `license`, `version` | |
  | `type` | `release_type`, `releasetype` |
  | `created` | `created_at` |
  | `updated` | `updated_at` |
  | `file` | `path` |

  `file`은 그 버전의 파일 경로 중 하나가 맞으면 돼요(`file ~= *.jar`). 저장소별 storage가 없어서 `storage` 필드는 두지 않아요.
* 날짜 값은 `2026-01-31`(UTC 자정), RFC 3339, Unix 초예요. `type`에는 여섯 종류만 받아요.
* `text=`는 키·이름·설명에 그 글자가 들어 있는지예요(글롭 문자도 글자 그대로). `query`와 `text`가 둘 다 없으면 모든 버전이에요.
* 읽지 못하면 `400 { error, start, end }`(글자 위치)예요. 화면이 그 부분에 밑줄을 그어요.
* 권한은 SQL 안에서 걸러요. 목록에 보이는 저장소(`visibility::listed`, 활성)만 넣어요. 가져온 뒤 거르지 않아서 쪽 나누기와
  `total`이 정확해요. 값은 모두 바인딩 인자로 넣어요(`search::to_sql`).
* 콘솔에는 검색이 없어요. 관리자도 둘러보기 화면을 쓰면 되고(콘솔 세션 쿠키를 그대로 써요), 콘솔은 저장소 관리 화면으로 둬요.

### 5.3 배지

`GET /badge/{저장소}/{프로젝트 키}`(키에 `/`가 있어도 돼요). shields.io "flat" 모양 SVG를 서버가 직접 그려요.
밖으로 나가는 요청은 없어요.

* 쿼리:
  * `type=stable,rc`: 고를 종류. 기본은 stable이고, 맞는 것이 없으면 모든 버전 중 가장 높은 것이에요.
  * `label=`: 기본은 프로젝트 이름이에요.
  * `style=flat-square`
  * `color=`: 16진수 3·6자리. 기본 오른쪽 색은 정식 파랑, 그 밖 주황이에요.
* 배지는 다운로드처럼 읽을 수 있을 때만 그려요. 아니면 없는 것과 같은 404예요(있는지도 알리지 않아요).
* 공개·숨김 저장소는 `Cache-Control: public, max-age=300`, 비공개는 `private`이에요.
  `<img>`는 인증을 보내지 않으니 비공개 저장소 배지는 README에서 보이지 않아요. 둘러보기 화면도 그렇게 안내해요.
* 글자 폭은 Verdana 11px 근사값으로 재고 `textLength`로 맞춰요.

### 5.4 저장소 소개 페이지

* `settings.page`(Markdown, 64 KiB까지)예요. 설정 파일, `POST·PUT /api/admin/repos`, 콘솔 명령 `repo.update`의 설정으로 넣어요.
  공백뿐이면 지워요.
* 콘솔 설정 탭에는 고치는 칸이 없어요. 그 탭에서 다른 설정을 저장해도 `page`와 `docker`(도메인)는 지금 값을 그대로 보내요.
  콘솔 `repos` 주제와 관리 REST의 저장소 설정에 `page`, `cleanup`, `docker`가 보여요.
* 서버가 HTML로 바꿔요(`pulldown-cmark`: 표, 취소선, 할 일, 각주).
  * 날 HTML은 글자로 보여요.
  * 링크·그림 주소는 상대 주소, `#`, `http(s)`, `mailto`만 남겨요(`javascript:` 등은 `#`).
  * 화면의 CSP(`script-src 'self'`, 인라인 스타일 없음)가 한 겹 더 막아요.

### 5.5 둘러보기 화면과 REST

`/browse/`(한 페이지, `#/...` 주소)예요. 바꾸는 동작은 없어요.
서버의 `/`는 콘솔에 로그인한 관리자와 첫 관리자를 만들기 전에는 `/console/`로, 그 밖에는 이 화면으로 보내요.
그래서 로그인하지 않은 사람이 서버 주소를 열면 공개 저장소를 봐요.

| 경로 | 하는 일 |
|---|---|
| `GET /api/browse/repos` | 목록에 보이는 저장소(공개 범위 규칙, 비활성 제외)와 프로젝트 수 |
| `GET /api/browse/repos/{repo}` | 저장소 하나: 형식·종류·공개 범위, 클라이언트 주소, Docker 도메인, 보이는 group 멤버, 소개 HTML |
| `GET /api/browse/repos/{repo}/projects?q=&limit=&offset=` | 프로젝트 목록(키 순서, 최신·시험판, 버전 수) |
| `GET /api/browse/repos/{repo}/project?key=` | 프로젝트와 버전 목록(높은 것부터), 프로젝트 전체에 딸린 파일 |
| `GET /api/browse/repos/{repo}/project/files?key=&version=` | 한 버전의 파일. 타임스탬프 스냅샷 파일에는 `build`(`20261202.081100-6`)가 붙어요 |
| `GET /api/browse/repos/{repo}/tree?path=` | 폴더 바로 아래 항목(폴더 먼저, 1000개까지) |

* 목록과 검색은 `visibility::listed`를 따라요. 이름으로 연 저장소는 다운로드처럼 읽을 수 있으면 보여요(숨김은 익명도 봐요).
  못 읽으면 익명 401, 로그인 403이에요. 없는 이름은 로그인한 사용자에게 404, 익명에게는 못 읽는 저장소와 같은 401이에요.
  비활성이면 403이에요. 공개 범위는 3장 "공개 범위와 비활성"에 있어요.
* 인증은 Basic(비밀번호·토큰), Bearer, 콘솔 세션 쿠키예요.
  * 화면의 로그인은 계정 화면처럼 비밀번호를 탭의 메모리에만 두고 `Authorization`으로 보내요.
  * 콘솔에 로그인한 관리자는 그 세션으로 봐요.
  * 요청에 `X-Requested-With: goatgan`을 붙여 브라우저 암호 창이 뜨지 않아요.
* 화면:

  | 화면 | 내용 |
  |---|---|
  | 첫 화면 | 남색 띠에 프로젝트 검색 칸과 저장소·프로젝트 수. 그 아래 형식별(Maven, npm, NuGet, Docker, Cargo, Raw)로 묶은 저장소 줄에 종류, 빌드에 붙일 주소와 복사 단추, 프로젝트 수. 익명에게는 공개 저장소만 보이고, 없으면 로그인 단추를 보여요 |
  | 저장소 | 소개, 프로젝트 찾기·쪽 나누기, 클라이언트 설정 복사 |
  | 파일 | 폴더 따라가기, 파일 받기 링크 |
  | 프로젝트 | 정보, 버전 표와 종류, 고른 버전의 파일, 그 버전을 쓰는 설정 조각, 배지와 Markdown |
  | 검색 | 결과, 오류 위치, 문법 안내 |

* 설정 조각은 이 서버의 주소(`/repository/{저장소}/`, NuGet hosted의 `v3/index.json`, Docker `호스트/저장소/이미지` 또는 도메인)를 써요.
* 프로젝트 화면의 파일 표는 검증 파일(`.sha1`, `.md5`, `.sha256`, `.sha512`, `.asc`)을 본 파일 줄에 작은 링크로 접어요.
  스냅샷 파일은 `build`별로 묶어 새 빌드부터 보여줘요. 맨 위 빌드가 클라이언트가 받는 것이에요(`maven-metadata.xml`의 최신).
* 관리자(`admin`)에게는 파일 표 아래에 "콘솔에서 파일 보기"가 나와요. 그 버전의 파일이 모두 든 가장 깊은 폴더를
  콘솔 `#/repos/<저장소>/files/<폴더>`로 열어요. 콘솔 저장소 머리의 "둘러보기에서 보기"는 `/browse/#/r/<저장소>`로 와요.
* 파일 보기는 WebSocket이 아니라 REST예요.
* 글꼴은 콘솔 것(`/console/fonts/`)을 같이 써요. 어두운 테마는 OS 설정을 따라요.
* OpenAPI에는 `browse` 태그로 있어요. utoipa는 이름이 같은 스키마를 말없이 하나로 합쳐서, 둘러보기 스키마 이름에는
  `Browse`·`Search`·`Project`를 붙여 관리 API 스키마(`RepoSummary` 등)와 겹치지 않게 해요. `tests/openapi.rs`가 확인해요.

### 5.6 색인을 두는 이유와 DB 엔진

색인 없이 요청마다 `assets`를 형식별 `parse_coordinates`로 묶는 방식을 재 보면 색인이 필요해요.
maven proxy 저장소 하나에 assets 10만 개(패키지 1만 개)를 넣고 release 빌드에서 다섯 번 잰 중앙값이에요.

* 모든 패키지 목록은 351 ms였어요. 행 10만 개를 sqlx로 읽는 데 213 ms, 묶는 데 115 ms가 들었어요.
  다섯 열만 읽고, 찾는 말을 SQL `instr`로 먼저 거르면 찾기 38 ms, 상세 45 ms였어요.
  모든 열을 읽고 거르지 않으면 셋 다 600 ms 안팎이었어요.
* 엔진은 병목이 아니에요. 같은 표에서 `count(*)`는 5 ms였어요(파이썬 `sqlite3`). 시간은 행을 Rust 값으로 옮기고 묶는 데 들어요.

그래서 DB 엔진은 SQLite(sqlx)로 두고, Limbo(SQLite의 Rust 재작성, 지금 이름은 Turso Database)는 쓰지 않아요.

* 엔진을 바꿔도 위 비용은 거의 그대로예요.
* 정식판이 없어요. 2026년 9월 태그가 `v0.8.0-pre.11`이고, 내세우는 MVCC 동시 쓰기도 개발 중이에요.
* sqlx 드라이버가 없어서 `goatgan-server`의 쿼리 98곳과 마이그레이션을 새 API로 옮겨야 해요.

다시 볼 조건은 두 가지가 함께 맞을 때예요. 1.0과 sqlx 드라이버(또는 운영 사례)가 나와야 하고,
쓰기 경합(동시 업로드, proxy 캐시 쓰기)이 실제 병목으로 측정돼야 해요.

## 6. 화면 언어

콘솔(`/console/`), 둘러보기(`/browse/`), 계정 화면(`/account`, `/password-reset`), npm 웹 로그인 화면을
실행 중에 한국어와 영어로 바꿔요. 애드온 팩으로 언어를 더할 수 있어요. API의 오류 메시지는 영어예요.

### 6.1 원문 키와 팩

* **원문이 키예요.** 화면은 한국어로 쓰고, 그 한국어 문구로 다른 언어의 문구를 찾아요(gettext 방식).
  * 스크립트는 `tr("파일 {n}개", { n })`, 정적 HTML은 `data-i18n`, `data-i18n-attr`를 써요.
  * 한국어는 팩이 필요 없어요.
  * 한 한국어 문구가 자리마다 다른 영어가 돼야 하면 키를 따로 둬요(오류 문장 안의 "저장소 정보"와 제목 "저장소").
* **팩**은 JSON 파일 하나에 언어 하나예요.

  ```json
  { "lang": "ja", "name": "日本語",
    "messages": { "저장소": "リポジトリ", "파일 {n}개": { "other": "{n} 件" } } }
  ```

  값은 문자열이거나 `Intl.PluralRules` 범주(`zero`, `one`, `two`, `few`, `many`, `other`)별 묶음이고, `n` 인자로 골라요.
  `{이름}` 자리는 인자로 채워요. 내장 팩은 `crates/goatgan-server/i18n/`의 `ko.json`과 화면별 `en.*.json`이에요.

### 6.2 애드온 팩

* `i18n.extraDir`(설정 파일 기준 상대 경로, 예시 설정은 `./i18n.d`)의 `*.json`을 시작할 때 파일 이름 순서로 읽어요.
* 새 `lang`이면 언어가 늘고, 있는 언어면 그 문구를 덮어써요(내장 영어 문구 고치기). 다시 빌드하지 않아도 돼요.
  고친 팩은 서버를 다시 시작하면 보여요.
* 형식이 틀린 팩(언어 태그, 복수형 이름, 값 종류, 모르는 필드)은 룰셋처럼 시작을 멈춰요.
* 번역할 문구 전체는 내장 `en.*.json`의 키예요. 팩에 없는 문구는 영어, 영어에도 없으면 한국어 원문으로 보여요.

### 6.3 서버와 화면 런타임

* **서버** (`src/i18n.rs`):

  | 경로 | 내용 |
  |---|---|
  | `GET /i18n/langs.json` | 언어 목록 `[{ lang, name }]` |
  | `GET /i18n/<lang>.json` | 그 언어의 문구(합친 것) |
  | `GET /i18n/i18n.js` | 화면 런타임(`i18n/i18n.js`) |

  인증 없이 열려 있고 `no-cache` + ETag예요.
* **언어 고르기**: 각 화면의 언어 선택 상자예요. 고른 언어는 `localStorage`(`goatgan.lang`)에 둬서 같은 서버의 화면이 함께 따라요.
  처음에는 브라우저 언어 중 팩이 있는 것, 없으면 영어예요. 바꾸면 다시 불러오지 않고 그 자리에서 다시 그려요.
* **테마 고르기**: 관리 콘솔과 둘러보기 화면의 테마 선택 상자예요(시스템, 라이트, 다크). 고른 값은 `localStorage`(`goatgan.theme`)에 두고, 없으면 시스템 설정을 따라요. `console/theme.js`가 `<head>`에서 `<html data-theme>`을 정해서 첫 그림부터 고른 테마로 그려요.
* 계정·npm 로그인 화면은 문장 중간에 `<code>`나 링크가 끼는 곳에 `data-i18n-rich="…{cmd}…"`를 써요.
  속성값이 키이고, `{이름}` 자리에 `data-slot="이름"`인 자식 요소를 넣어요(`common.js`의 `drawRich`, npm 로그인 화면에는 같은
  코드를 따로 둬요). 이 화면들은 팩을 받기 전(최대 2초) 본문을 숨겨서, 영어 사용자에게 한국어가 잠깐 비치지 않아요.
* **CSP**: 콘솔과 둘러보기는 `<script src="../i18n/i18n.js">`로 실어요. 인라인 스크립트만 허용하는 계정·npm 로그인 화면은 서버가
  런타임을 페이지에 넣어요. 문구는 같은 출처의 `fetch`로 받아요(`connect-src 'self'`).

### 6.4 빠뜨림 검사

* `tests/i18n.rs`가 화면 소스의 한국어 문자열(큰따옴표 리터럴, HTML 글자와 속성)마다 영어 팩에 같은 `{자리}`를 가진 문구가
  있는지, 영어 팩에 쓰이지 않는 문구가 없는지 봐요.
* 템플릿 문자열이나 작은따옴표 안의 한국어는 실패로 봐요(키가 될 수 없어서).
* 검사기는 정규식 리터럴 안의 `//`를 주석으로 읽어요. 그런 정규식은 다르게 써요.

## 7. 데이터 모델과 DB

메타데이터는 DB 하나에 둬요. 기본은 `data.dir`의 SQLite 파일(`goatgan.db`)이고, `database.url`(7.3)을 주면 PostgreSQL, MySQL,
MariaDB, SQL Server를 써요. 다섯 DB가 같은 표와 같은 쿼리를 써요(7.4). 시각 열은 모두 Unix 초(정수)이고, 참·거짓은 정수 0·1이에요.

### 7.1 테이블

**저장소와 파일**

| 테이블 | 열 | 설명 |
|---|---|---|
| `repositories` | `id`, `name`(유일), `format`, `kind`(`hosted`·`proxy`·`group`), `storage`(기본 `default`), `config_json`, `active`(0·1, 기본 1), `created_at`, `updated_at` | 저장소 정의. `storage`는 파일을 두는 storage(2.1). `active`가 0이면 비활성(3장 "공개 범위와 비활성") |
| `assets` | `id`, `repo_id`, `path`, `blob_sha256`, `kind`, `content_type`, `size`, `origin`(`upload`·`proxy`·`import`), `cached_at`, `expires_at`, `upstream_etag`, `upstream_last_modified`, `last_accessed_at` | 저장소 안의 파일(`(repo_id, path)` 유일) → 블롭. 만료, 원격 ETag·Last-Modified, 마지막 접근 시각(10장) |
| `blobs` | `storage`, `sha256`(둘이 키), `size`, `created_at`, `ref_count` | storage별 내용 주소 블롭과 참조 수(2.1, 10.3) |
| `negative_cache` | `repo_id`, `path`, `until` | proxy에서 없다고 확인한 경로를 기억해요 |

**프로젝트 색인** (5장)

| 테이블 | 열 | 설명 |
|---|---|---|
| `projects` | `id`, `repo_id`, `project_key`(대소문자 없이), `scope`, `name`, `description`, `license`, `homepage`, `created_at`, `updated_at` | `(repo_id, project_key)` 유일 |
| `project_versions` | `id`, `project_id`, `version`, `release_type`(`stable`·`snapshot`·`alpha`·`beta`·`rc`·`pre`), `created_at`, `updated_at` | `(project_id, version)` 유일 |
| `project_assets` | `asset_id`(키), `project_id`, `version_id` | 파일 → 프로젝트·버전. 프로젝트 전체에 딸린 파일(npm 패키지 문서)은 `version_id`가 NULL |
| `project_index_state` | `repo_id`(키), `indexed_at` | 파일을 모두 색인한 저장소. 없는 저장소는 시작할 때 색인해요 |

**포맷별 부가 정보**

| 테이블 | 열 | 설명 |
|---|---|---|
| `cargo_crates` | `repo_id`, `crate`, `description` | `cargo search`의 설명. `crate`는 색인 파일 경로처럼 소문자 이름 |
| `cargo_crate_owners` | `repo_id`, `crate`, `user_id`, `created_at` | `cargo owner`의 소유자(3장 Cargo) |
| `oci_referrers` | `asset_id`(키), `subject`, `media_type`, `artifact_type`, `size`, `annotations` | `subject`가 있는 매니페스트. referrers API용(3장 Docker). 매니페스트 파일이 지워지면 함께 지워져요 |

**사용자와 인증**

| 테이블 | 열 | 설명 |
|---|---|---|
| `users` | `id`, `username`(유일), `password_hash`, `role`(기본 `reader`), `display_name`, `email`, `created_at` | 빈 문자열은 값 없음. 이메일은 비어 있지 않으면 대소문자 없이 유일(4.2) |
| `api_tokens` | `id`, `user_id`, `token_hash`(유일), `name`, `expires_at`, `scopes`, `created_at`, `last_used_at`, `secret` | `scopes`는 쉼표로 이은 스코프(3장 "권한"). `last_used_at`은 토큰마다 1분에 한 번까지 갱신해요. `secret`은 값을 보관한 토큰의 암호문이고(`src/token_vault.rs`, 3장 "권한"의 토큰 값 보관), NULL이면 해시만 둬요 |
| `repo_permissions` | `user_id`, `repo_id`, `perm`(`read`·`write`·`admin`) | 저장소별 권한(3장 "권한") |
| `console_sessions` | `id`, `id_hash`(유일), `user_id`, `created_at`, `expires_at` | 콘솔 로그인 세션. 쿠키에는 난수 id, DB에는 SHA-256만 둬요. 로그아웃과 비밀번호 변경 때 지워요 |
| `password_resets` | `token_hash`(키), `user_id`, `expires_at` | 열린 재설정 링크(4.4). 쓰였을 때, 그 사용자의 비밀번호나 이메일이 바뀔 때 지워요 |

**감사**

| 테이블 | 열 | 설명 |
|---|---|---|
| `audit_log` | `id`, `at`, `username`, `action`, `target`, `detail_json` | 감사 기록(11장 감사 기록 이름 표). `(username, id)` 색인 |

**서버 설정**

| 테이블 | 열 | 설명 |
|---|---|---|
| `server_settings` | `key`(키), `value`, `updated_at`, `updated_by` | 콘솔에서 바꾼 `listen`, `baseUrl`(8.2). 있으면 설정 파일 값보다 앞서요. 없는 키는 설정 파일 값을 써요 |

* 저장소·사용자를 지우면 딸린 행(`assets`, `negative_cache`, 프로젝트 색인, Cargo·OCI 정보, 토큰, 권한, 세션, 재설정 링크)은
  외래 키(`ON DELETE CASCADE`)로 함께 지워져요. `assets`가 가리키는 `blobs` 행은 외래 키 없이 참조 수로 관리하고(저장소의
  storage와 `blob_sha256`으로 찾아요) GC가 지워요(10.3).
* 색인: `assets(blob_sha256)`, `assets(repo_id, path)`, `project_versions(updated_at)`, `project_assets(project_id)`,
  `project_assets(version_id)`, `oci_referrers(subject)`, `console_sessions(user_id)`, `password_resets(user_id)`,
  `audit_log(username, id)`.

### 7.2 스키마 파일

스키마는 DB마다 폴더 하나에 번호 붙은 파일로 있고, DB를 열 때 `src/db/migrate.rs`가 번호 순서로 적용해요.

| 폴더 (`crates/goatgan-server/migrations/`) | DB | 적용 |
|---|---|---|
| `./` | SQLite | `sqlx::migrate!` |
| `postgres/` | PostgreSQL | `sqlx::migrate!` |
| `mysql/` | MySQL, MariaDB | `sqlx::migrate!` |
| `sqlserver/` | SQL Server | `migrate.rs`의 실행기. `GO` 줄로 나눈 배치를 돌리고 같은 `_sqlx_migrations` 표에 기록해요 |

* 스키마를 바꿀 때는 네 폴더에 각각 새 파일을 더하고 있는 파일은 고치지 않아요. 번호는 폴더마다 따로 늘어나요.
* `tests/databases.rs`가 각 DB의 표·열 목록을 SQLite와 비교해요. 한 폴더만 고치면 실패해요.
* sqlx는 마이그레이션 파일의 바이트로 체크섬을 만들고, DB에 남은 값과 다르면 열지 않아요(`tests/migrations.rs`).
  `.gitattributes`가 모든 폴더의 마이그레이션 파일을 LF로 고정해서 어느 체크아웃에서 빌드해도 체크섬이 같아요.
* SQLite의 `0003_storages.sql`은 `-- no-transaction`으로 돌아요. 외래 키를 끈 채 직접 연 트랜잭션 안에서 `blobs`와 `assets`를 다시 만들어요.
  외래 키가 켜져 있으면 `assets`를 지울 때 그것을 가리키는 표(`project_assets`, `oci_referrers`)까지 지워지기 때문이에요.
* 다른 DB와 같은 모양으로 맞추는 규칙:
  * 텍스트 키 열(경로, 이름, 해시)은 대소문자와 바이트를 구분해요. MySQL·MariaDB는 `utf8mb4_bin`, SQL Server는 `Latin1_General_100_BIN2_UTF8`
    정렬 규칙을 열 정의에 적어요. DB 기본 정렬 규칙에 기대지 않아요.
  * 이메일처럼 대소문자 없이 유일해야 하는 열은 소문자로 바꾼 생성 열(MySQL·MariaDB `email_key`)이나 식 인덱스로 막아요.
  * 자동 증가 id는 PostgreSQL `GENERATED BY DEFAULT AS IDENTITY`, MySQL `AUTO_INCREMENT`, SQL Server `IDENTITY`예요.
  * 인덱스가 없는 긴 값(`config_json` 등)은 PostgreSQL `TEXT`, MySQL `LONGTEXT`, SQL Server `VARCHAR(MAX)`예요.

### 7.3 설정

```yaml
database:
  url: postgres://goatgan@db.local:5432/goatgan   # 없으면 sqlite:<data.dir>/goatgan.db
  # mysql://, mariadb://, sqlserver://host:1433/goatgan?encrypt=true&trustServerCertificate=false
  password: { env: GOATGAN_DB_PASSWORD }           # 또는 { file: /etc/goatgan/db-password }. URL에 비밀번호를 쓰지 않아도 돼요
  maxConnections: 16
```

* 환경 변수 `GOATGAN_DATABASE_URL`이 있으면 `database.url`보다 앞서요.
* `mysql://`로 연결했는데 `SELECT VERSION()`에 `MariaDB`가 있으면 MariaDB 방언으로 바꿔요. `mariadb://`는 명시용이에요.
* TLS는 PostgreSQL·MySQL이 URL의 `sslmode`·`ssl-mode`, SQL Server가 `encrypt`·`trustServerCertificate`를 따라요. SQL Server의 모르는
  URL 옵션은 시작을 거절해요.
* 지원 버전은 PostgreSQL 13, MySQL 8.0.19, MariaDB 10.6, SQL Server 2019(UTF-8 정렬 규칙) 이상이에요.
* DB에 사용자를 만들 권한은 필요 없어요. 운영자가 빈 DB와 그 DB의 표를 만들 수 있는 계정을 줘요.

### 7.4 이식 가능한 SQL (`src/db/sql.rs`, `src/db/backend.rs`)

SQL은 모두 `src/db.rs`와 `src/db/*.rs`에 한 번만 있어요. 다른 모듈은 `Db` 메서드만 불러요.

* 쿼리는 `q("... ?")`로 쓰고 `?` 자리표시자를 `Dialect`가 `$1`(PostgreSQL), `@P1`(SQL Server)로 바꿔요. MySQL·MariaDB에서는 `"이름"`을
  백틱으로 바꿔요. 결과 행은 `Row`로 받아 `FromRow`(`from_row!`)로 구조체로 옮겨요.
* DB마다 다른 문장은 `Dialect`가 만들어요.

| 쓰임 | 만드는 것 |
|---|---|
| 있으면 고치고 없으면 넣기 | `upsert`: SQLite·PostgreSQL `ON CONFLICT DO UPDATE`, MySQL `INSERT ... AS new ON DUPLICATE KEY UPDATE`, MariaDB `... VALUES(c)`, SQL Server `MERGE ... WITH (HOLDLOCK)` |
| 이미 있으면 넘어가기 | `insert_ignore`. MySQL의 `INSERT IGNORE`는 다른 오류까지 삼켜서 쓰지 않아요 |
| 넣은 행의 id | `Q::insert_id`: `RETURNING id`, `OUTPUT INSERTED.id`, 드라이버가 주는 마지막 id |
| 페이지 | `Q::page`: `LIMIT ? OFFSET ?`, SQL Server는 `OFFSET ? ROWS FETCH NEXT ? ROWS ONLY` |
| 목록 인자 | `in_list(n)`로 자리표시자를 펼쳐요. SQL Server 인자 한도(2100) 때문에 1000개씩 나눠 불러요 |
| 대소문자 없는 비교 | `ci_eq`, `ci_key_eq`, `ilike`(`LOWER(...) LIKE LOWER(?) ESCAPE '!'`, PostgreSQL `ILIKE`). `\`는 MySQL 문자열이 따로 읽어서 이스케이프 문자는 `!`예요 |
| 읽고 고칠 행 잠그기 | `for_update`(`FOR UPDATE`), SQL Server는 `locked`의 `WITH (UPDLOCK, HOLDLOCK)` |
| 문자열 자르기·정수 바꾸기 | `substr_from`, `left`, `last_char`, `position`, `int` |

* 유일 키 위반은 `is_unique_violation`이 다섯 DB의 오류를 같게 봐요. `DELETE ... RETURNING`, `json_each`, `GLOB`, `||` 같은 한 DB에만
  있는 문법은 쓰지 않아요.
* SQLite, PostgreSQL, MySQL, MariaDB는 sqlx로, SQL Server는 tiberius와 작은 연결 풀(`backend::mssql`)로 실행해요.
  커밋하지 않은 트랜잭션을 쥔 채 돌아온 SQL Server 연결은 버려요.

### 7.5 DB가 파일이 아닐 때

* **서버 하나만**: 서버는 저장소 목록, 작업, 접근 시각을 메모리에 둬서 여러 서버가 한 DB를 나눠 쓰면 안 돼요. DB 서버를 쓰면 시작할 때
  `server_lease` 표의 행(쥔 서버, 만료 시각)을 잡고 10초마다 늘려요(30초 만료). 다른 서버가 쥐고 있으면 `another server`로 시작하지 않아요.
  끝날 때 놓아요. 같은 호스트의 CLI는 SQLite와 같이 `goatgan.lock`(9.4)으로 막아요.
* **쓰기 순서**: 읽고 나서 쓰는 트랜잭션(`Db::write_tx`)은 SQLite에서는 `BEGIN IMMEDIATE`(10.3), DB 서버에서는 프로세스 안의 잠금 하나를
  쥐고 차례로 돌아요. 위 임대로 서버가 하나라서 쓰기 트랜잭션끼리 교착하지 않아요. 트랜잭션 밖의 문장 하나가 교착 상대로 골라져
  되돌려지면(PostgreSQL `40P01`·`40001`, MySQL·MariaDB `1213`, SQL Server `1205`) 세 번까지 다시 해요.
* **경로 길이**: `(repo_id, path)` 유일 인덱스가 MySQL·SQL Server의 키 길이 한도에 걸려서 경로는 모든 DB에서 760자까지예요
  (`service::MAX_PATH_CHARS`). SQLite에서도 같은 한도를 둬서 DB를 바꿔도 받는 경로가 같아요.
* **업데이트 백업**: DB 서버는 파일을 복사해 둘 수 없어요. 그래서 업데이트가 마이그레이션을 더하면 운영자의 백업 확인을 받아요(14.3).
* **옮기기**: `goatgan db copy --to <url> [--password-env NAME]`는 서버가 꺼진 상태에서 지금 DB의 모든 행을 빈 DB로 옮겨요.
  SQLite에서 DB 서버로 처음 갈 때와 DB 서버끼리 옮길 때 써요. 외래 키 순서로 표마다 500행씩 복사하고, 끝나면 표마다 행 수를 비교해요.
  id는 그대로 옮기고 자동 증가의 다음 값을 맞춰요. 지나가는 행(`negative_cache`, 콘솔 세션, 임대)은 옮기지 않아요. 대상 DB에
  저장소·사용자·감사 기록·블롭이 하나라도 있으면 거절해요. 블롭 내용은 storage에 그대로 있어서 옮기지 않아요.

## 8. OS 서비스와 배포 패키지

망분리 사이트에서는 서버에 바이너리 하나만 두고 OS가 기동·재시작을 맡는 운영이 기본이에요.
그래서 서비스 연동을 외부 래퍼(NSSM, 직접 쓴 unit 파일 등) 없이 **바이너리에 내장**해요.

### 8.1 명령 체계

```
goatgan [run] [--config PATH]                포그라운드 실행 (개발, Docker, 직접 실행)
goatgan service install [--config PATH] [--data-dir PATH] [--start] [--open-firewall]
goatgan service uninstall [--purge] [--yes]  서비스 등록 해제와 방화벽 규칙 삭제 (--purge: 설정·데이터까지 삭제, 확인 프롬프트)
goatgan service start | stop | restart | status
goatgan service run --config PATH            OS가 호출하는 진입점 (사람이 직접 쓰지 않음)
goatgan setup [--username NAME] [--password-stdin] [--listen ADDR] [--base-url URL]   첫 관리자 (4.5)
goatgan reset-password NAME [--password-stdin]                                       잊은 비밀번호 (4.5)
goatgan seed --file PATH [--dry-run] [--tokens-out PATH]                             저장소·사용자·권한·토큰 한 번에 만들기 (8.7)
goatgan healthcheck [--url URL]              /health가 200이면 0, 아니면 1로 끝나요 (컨테이너 HEALTHCHECK, 8.6)
goatgan db copy --to URL [--password-env NAME]   지금 DB의 모든 행을 빈 DB로 옮기기 (7.5)
```

* `install`과 `uninstall`은 root 또는 관리자 권한이 필요해요. 권한이 없으면 스스로 권한을 올리지 않고,
  필요한 권한과 다시 실행할 명령을 출력한 뒤 종료해요.
* `install`은 같은 이름의 서비스가 이미 있으면 덮어쓰지 않고 실패해요. 갱신은 `uninstall` 후 `install`,
  또는 패키지 업그레이드로 해요.
* `status`는 OS의 서비스 상태와 `/health` 응답을 함께 보여줘요.
* `install --open-firewall`은 다른 PC가 접속하도록 방화벽 규칙을 더해요(8.2 "방화벽"). 없으면 방화벽이 막고 있는지만 알려 주고,
  나중에 콘솔에서 허용할 수 있어요.

### 8.2 공통 런타임

```
goatgan-server/src/host/
├─ mod.rs       serve(): 기동 순서·종료 처리, Supervisor trait, 설정 경로, 기본 설정, 로그 (OS 무관)
├─ unix.rs      #[cfg(unix)]    SIGTERM/SIGINT/SIGHUP, sd_notify(READY, STOPPING, WATCHDOG)
├─ systemd.rs   unit 파일 생성(어디서나 컴파일, 테스트) + #[cfg(linux)] install/uninstall/start/stop/status
├─ windows.rs   #[cfg(windows)] SCM 디스패처, 제어 핸들러, 상태 보고, 서비스 등록·해제
├─ firewall.rs  방화벽 규칙 확인·추가·삭제 (#[cfg(windows)] netsh, #[cfg(linux)] firewalld·ufw)
└─ eventlog.rs  이벤트 ID(어디서나 컴파일, 메시지 테이블 테스트) + #[cfg(windows)] 소스 등록·해제, ReportEventW
```

* **종료 신호 하나로 통일**: SIGTERM/SIGINT(Linux)와 Stop/Shutdown/Preshutdown(Windows)을 모두
  `tokio_util::sync::CancellationToken` 하나로 바꿔요. Axum graceful shutdown, 네트워크 프로브 루프,
  백그라운드 flush가 이 토큰을 따라 멈춰요.
* **종료 순서**: 새 연결 거부 → 진행 중 요청 마무리(기본 30초, `server.shutdownTimeout`) → 블롭 fsync
  일괄 flush → SQLite 연결 종료 → 프로세스 종료. 시간 안에 끝나지 않은 업로드는 임시 파일만 남고
  메타데이터에는 기록되지 않아요(스풀 후 rename·업로드 구조라 반쪽 블롭이 생기지 않아요).
* 시작 직후(1초 안) 중지 신호가 와도 정상 종료로 보고해요. `serve()`가 종료 토큰을 먼저 확인해요
  (`tests/lifecycle.rs`의 `stop_right_after_start_is_a_clean_exit`).
* **준비 완료 시점**: 마이그레이션 → 관리자 생성 → 리스너 바인드까지 끝난 뒤에 OS에 "실행 중"을 알려요.
  포트를 잡지 못하면 실패로 보고하고 0이 아닌 코드로 종료해서 OS의 재시작 정책이 동작하게 해요.
* **응답 압축**(`src/compression.rs`): 리버스 프록시 없이도 텍스트 응답(`text/*`, JSON, XML, JavaScript, SVG)은 1 KiB를 넘으면
  `Accept-Encoding`에 따라 zstd나 gzip으로 보내요. jar, tgz, nupkg처럼 `Content-Type`이 텍스트가 아닌 파일, `HEAD`, `/v2/`,
  이벤트 스트림은 저장한 그대로예요. 압축한 응답의 `ETag`는 weak(`W/`)이고, `If-None-Match`는 weak 비교라 `304`가 그대로 동작해요.
* **주소 바꾸기**: 듣는 주소(`server.listen`)와 서버 주소(`server.baseUrl`)는 콘솔 설정 화면(명령 `server.setEndpoint`)이나
  `PUT /api/admin/server/endpoint`로 실행 중에 바꿔요(`src/endpoint.rs`, `src/ops/server.rs`).
  * `admin`만 바꿔요. 재설정 메일 링크, Docker 토큰 realm, npm 웹 로그인이 사람과 자격 증명을 `baseUrl`로 보내기 때문이에요.
  * 바꾼 값은 DB의 `server_settings`에 두고, 다음 시작부터도 설정 파일 값보다 앞서요. `null`이나 설정 파일과 같은 값을 보내면
    그 키를 지워 설정 파일 값으로 돌아가요.
  * 새 `listen`은 먼저 열어 보고, 열리면 저장해요. 열지 못하면 아무것도 바뀌지 않고 `400`이에요. 새 리스너로 바로 받기 시작하고,
    이전 리스너는 10초 뒤에 닫아서 콘솔이 새 주소로 옮겨 갈 시간을 줘요.
  * 주소가 필요한 곳(콘솔 WebSocket의 허용 `Origin`, 보안 쿠키, npm 웹 로그인, OCI 토큰 realm, 재설정 메일 링크, 번들 출처,
    둘러보기의 클라이언트 예시)은 쓸 때마다 지금 값을 읽어요. `baseUrl`이 없으면 `http://localhost:<포트>`(`server.tls`가 있으면 `https`)로 추정해요.
  * 콘솔 WebSocket은 `Origin`이 `baseUrl`의 출처이거나, 요청의 `Host`와 같은 호스트일 때 받아요. 그래서 `baseUrl`을 정하기 전에도
    다른 주소로 연 콘솔이 붙어요. 로그인 쿠키나 1회용 티켓이 따로 있어서 DNS rebinding으로는 붙지 못해요.
  * 감사 기록 `server.endpoint`를 남기고 `service` 토픽으로 새 값을 알려요.
* **내장 TLS** (`server.tls`, `src/tls.rs`): 설정하면 `listen` 포트가 HTTPS만 받아요. 같은 포트에서 평문을 함께 받지 않고,
  HTTP→HTTPS 리다이렉트 포트도 열지 않아요. 리버스 프록시 뒤에 두는 구성도 그대로 돼요.

  ```yaml
  server:
    tls:
      cert: /etc/goatgan/tls/fullchain.pem   # PEM 인증서 체인 (서버 인증서가 먼저)
      key: /etc/goatgan/tls/privkey.pem      # PEM 개인키 (PKCS#8, PKCS#1 RSA, SEC1 EC)
      reloadCheck: 30s                       # 파일이 바뀌었는지 보는 주기 (기본 30s)
  ```

  * 시작할 때 두 파일을 읽고 키가 인증서와 짝인지 확인해요. 읽지 못하면 서버가 뜨지 않아요. 상대 경로는 설정 파일 폴더 기준이에요.
  * `reloadCheck`마다 두 파일의 수정 시각을 보고, 바뀌었으면 다시 읽어 바꿔 끼워요. 새 연결부터 새 인증서를 받아요. 읽지 못하거나
    짝이 맞지 않으면(반쯤 쓴 파일 등) 경고 로그를 남기고 지금 인증서를 계속 써요. 다음에 파일이 또 바뀌면 다시 시도해요.
    인증서 갱신 도구가 파일만 바꾸면 되고 서버를 다시 시작할 필요가 없어요. 파일 감시 API는 쓰지 않아요(NFS, Windows에서 일정하지 않아서).
  * 핸드셰이크는 연결마다 따로 돌고 10초 안에 끝나야 해요. 느린 클라이언트가 다른 연결을 막지 않아요.
  * TLS 1.2, 1.3. 암호 공급자는 aws-lc-rs예요. ALPN은 `http/1.1`만 알려요(서버가 HTTP/2를 켜지 않아서). 클라이언트 인증서(mTLS)는 받지 않아요.
  * 콘솔에서 `listen`을 바꾸면 새 주소도 같은 인증서로 TLS예요.
  * `goatgan healthcheck`, `service status`, 업데이트 뒤의 버전 확인은 `https://127.0.0.1:<포트>/health`로 물어요. 인증서의 이름이
    127.0.0.1이 아니라서 이 요청만 인증서를 확인하지 않아요(이 PC로 가는 요청이고 비밀이 없어요).
  * Linux 서비스(8.3)는 `ProtectSystem=strict`라 `/etc` 아래 파일은 읽을 수 있지만, `ProtectHome=true`라 `/home` 아래는 보지 못해요.
    인증서는 `/etc/goatgan/tls`처럼 `/home` 밖에 둬요.
  * 시험: `tests/tls.rs`(HTTPS 응답, 평문 요청 거절, 파일 교체 반영, 깨진 파일 무시, 콘솔의 주소 바꾸기 뒤 TLS, 짝이 맞지 않으면 시작 실패).
* **방화벽**: 다른 PC가 서버에 닿도록 OS 방화벽 규칙을 확인하고 더하거나 지워요(`host/firewall.rs`). 콘솔 설정 화면(명령
  `server.firewall`, `server.setFirewall`), `GET`·`PUT /api/admin/server/firewall`, `service install --open-firewall`이 같은 코드예요.

  | OS | 방화벽 | 규칙 |
  |---|---|---|
  | Windows | Windows Defender 방화벽 (`netsh advfirewall`) | 이름 `Goatgan`, 들어오는 연결, `program=<goatgan.exe>`. 프로그램 규칙이라 포트를 바꿔도 그대로예요 |
  | Linux | firewalld가 실행 중이면 firewalld, 아니면 켜진 ufw | 듣는 포트의 `<포트>/tcp`. firewalld는 실행 중 규칙과 영구 규칙을 함께 바꿔요 |

  * 규칙을 바꾸려면 관리자 권한이 있어야 해요. 설치한 서비스는 그래서 Linux에서 root, Windows에서 LocalSystem으로 실행해요
    (8.3, 8.4). `goatgan run`처럼 일반 사용자로 실행하면 상태만 보여 주고 버튼은 꺼져요.
  * 포트 규칙(Linux)은 듣는 포트를 바꾸면 따라가요. 이전 포트가 열려 있었으면 새 포트를 열고 이전 포트를 닫아요.
  * firewalld와 ufw가 모두 꺼져 있거나 다른 OS면 다루지 않고 그렇다고 알려요. 그 밖의 방화벽(nftables 직접 설정, 클라우드 보안 그룹)은
    직접 열어요.
  * 바꿀 때 감사 기록 `server.firewall`을 남겨요. `service uninstall`과 msi 제거는 규칙을 지워요.
* **설정 경로 해석**: `--config` → `GOATGAN_CONFIG` → OS 기본 경로 → 내장 기본값 순서예요.
  서비스는 작업 디렉터리가 `/`나 `C:\Windows\System32`이므로, 설정 파일 안의 **상대 경로
  (`data.dir`, `formats.extraDir`, `i18n.extraDir`, `server.tls`의 `cert`·`key`)는 설정 파일이 있는 폴더 기준**으로 해석해요.

| 항목 | Linux | Windows |
|---|---|---|
| 기본 설정 | `/etc/goatgan/goatgan.yaml` | `%ProgramData%\Goatgan Repo\goatgan.yaml` |
| 기본 데이터 | `/var/lib/goatgan` | `%ProgramData%\Goatgan Repo\data` |
| 로그 | stderr → journald (터미널이 아니면 색상 코드 없음. stdout은 명령 결과용) | 설정 폴더의 `logs\goatgan.log.YYYY-MM-DD` (일 단위 회전, 14개 보관) + 시작·중지·치명적 오류는 이벤트 로그 "응용 프로그램"(원본 `Goatgan`) |
| 실행 계정 | `root` (권한은 아래 capability로 제한) | `LocalSystem` |
| 재시작 | `Restart=on-failure`, `RestartSec=5s` | SCM 복구 동작: 5초 후 재시작 2회, 이후 1분 후 재시작 |

### 8.3 Linux (systemd)

* `goatgan service install`이 `/etc/systemd/system/goatgan.service`를 만들고 `daemon-reload`, `enable`을 실행해요.
  `--start`가 있으면 바로 시작해요.
* 전통적인 double-fork 데몬화는 하지 않아요. systemd가 프로세스를 관리하고, 바이너리는 포그라운드로 돌아요.
* `Type=notify`: 준비가 끝나면 `READY=1`을, 종료를 시작하면 `STOPPING=1`을 보내요(`sd-notify` 크레이트).
  `WatchdogSec`가 설정되면 `WATCHDOG=1`도 주기적으로 보내요. systemd가 아닌 환경에서는 알림을 건너뛰어요.
* 생성하는 unit의 핵심 항목:

```ini
[Unit]
Description=Goatgan Repo artifact repository
After=network-online.target
Wants=network-online.target

[Service]
Type=notify
ExecStart=/usr/bin/goatgan service run --config /etc/goatgan/goatgan.yaml
ExecReload=/bin/kill -HUP $MAINPID
StateDirectory=goatgan
Restart=on-failure
RestartSec=5s
TimeoutStopSec=45s
LimitNOFILE=65536
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_NET_ADMIN CAP_NET_RAW
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/var/lib/goatgan -/etc/ufw -/lib/ufw -/run

[Install]
WantedBy=multi-user.target
```

* root로 실행하지만 capability는 낮은 포트 열기(`CAP_NET_BIND_SERVICE`)와 방화벽 바꾸기(`CAP_NET_ADMIN`, `CAP_NET_RAW`)만 남겨요.
  파일 시스템은 `ProtectSystem=strict`로 읽기 전용이고, 데이터 폴더와 ufw가 쓰는 곳(`/etc/ufw`, `/lib/ufw`, `/run`의 잠금 파일)만
  쓸 수 있어요. firewalld는 D-Bus로 바꿔서 따로 쓸 곳이 없어요.
* **설치 안전장치**:
  * 바이너리가 `/home`, `/root`, `/tmp`(그리고 `/var/tmp`, `/run/user`) 아래에 있으면 설치를 거부해요.
    `ProtectHome`, `PrivateTmp` 때문에 서비스가 그 파일을 실행할 수 없기 때문이에요.
  * 설정 파일은 `root:root 0600`이에요(원격 저장소 비밀번호가 들어갈 수 있어서). 데이터 폴더는 `0750`이에요.
* rootless 컨테이너에서는 systemd 샌드박스 옵션(`PrivateDevices` 등)이 마운트 네임스페이스를 만들지 못해
  실패해요. 실제 서버나 `--privileged` 컨테이너에서는 정상이에요.
* **SIGHUP**(`systemctl reload goatgan`)은 `formats.extraDir`의 사용자 룰셋을 다시 읽어요. 콘솔 명령 `rules.reload`,
  관리 REST `POST /api/admin/rules/reload`와 같은 코드(`src/ops/rules.rs`)예요. Windows에는 신호가 없어서 명령과 REST만 있어요.
  * 내장 룰셋 위에 `extraDir/*.yaml`을 파일 이름 순서로 얹어요. 내장 포맷과 이름이 같으면 덮어써요(시작할 때와 같아요).
  * 저장소마다 새 룰에 `ruleOverrides`를 다시 적용해 새 정의로 바꿔요. 시작할 때 포맷을 몰라 꺼 둔 저장소도
    룰셋이 생겼으면 이때 살아나요(결과의 `enabled`).
  * 전부 되거나 전부 안 돼요. YAML이 틀렸거나 어떤 저장소의 `ruleOverrides`가 새 룰에 맞지 않으면 `bad_request`,
    쓰고 있는 포맷의 룰셋이 없어졌으면 `conflict`로 답하고 지금 룰을 그대로 둬요. SIGHUP이면 오류를 로그에 남겨요.
  * 저장소 만들기·바꾸기·지우기와 같은 잠금으로 줄 세워요. 처리 중인 요청은 시작할 때 잡은 저장소 정의로 끝나요.
  * 성공하면 감사 기록 `rules.reload`(대상은 사용자 룰셋 이름, SIGHUP이면 사용자 `system`)와 저장소마다 `repos`의
    `upsert` 이벤트를 남겨요.
  * 다시 읽는 건 룰셋뿐이에요. 설정 파일의 다른 항목(포트, 저장소 목록, 네트워크 모드 등)은 다시 읽지 않아요.
    `extraDir` 경로 자체를 바꾸려면 다시 시작해요. 시작하는 동안 온 SIGHUP은 준비가 끝난 뒤 한 번 처리해요.
* systemd가 없는 배포판(OpenRC, SysV init)은 서비스 등록을 지원하지 않아요. 그 init 스크립트에서 `goatgan run`을 쓰면 돼요.

### 8.4 Windows (SCM)

* `windows-service` 크레이트를 써요. `goatgan service run`은 `service_dispatcher::start`로 SCM에 붙고,
  제어 핸들러가 Stop/Shutdown/Preshutdown을 받으면 Shutdown 토큰을 취소해요.
* 상태 보고: `StartPending`(wait hint 30초) → `Running` → `StopPending`(진행 중 요청을 마무리하는 동안
  checkpoint를 올리며 보고) → `Stopped`(종료 코드 포함).
* `goatgan service install`은 서비스 이름 `Goatgan`, 표시 이름 "Goatgan Repo", 시작 유형 **자동(지연 시작)**으로 등록하고,
  복구 동작(실패 시 재시작)과 설명을 함께 설정해요. 실행 경로는 따옴표로 감싼 절대 경로를 써요
  (공백이 있는 경로의 unquoted service path 문제 방지).
* 실행 계정은 `LocalSystem`이에요. 콘솔이 방화벽 규칙을 바꿀 수 있게 하려는 것이에요(8.2 "방화벽").
* **설정·데이터 폴더**: `%ProgramData%\Goatgan Repo`를 만들고, SYSTEM·Administrators만 모든 권한, Users 그룹에는 권한 없음으로 ACL을
  설정해요. `setup.code`, `session.key`가 이 폴더에 있기 때문이에요.
  * 폴더 이름은 서비스 이름이 아니라 표시 이름 `Goatgan Repo`를 써요(`host::WINDOWS_DIR_NAME`). msi는 이미 있는 폴더에도
    ACL을 덮어쓰니(8.5), 다른 제품의 폴더와 겹치면 그 제품을 망가뜨려요. 겹치지 않게 표시 이름 폴더를 써요.
    서비스 이름 `Goatgan`과 이벤트 원본 `Goatgan`은 폴더가 아니라 그대로 써요.
  * `service install`은 ACL을 설치가 새로 만든 폴더에만 적용해요. 이미 있던 폴더는 그대로 두고 안내만 해요.
  * `--config` 없이 기본 폴더를 쓰는데 그 폴더, `goatgan.yaml`, `data`가 이미 있으면, 소유자가 SYSTEM·Administrators·TrustedInstaller가
    아니거나 자기 ACL이 Everyone·Authenticated Users·Users·INTERACTIVE에게 쓰기·지우기·권한 바꾸기를 주면 설치를 거절해요.
    일반 사용자도 `%ProgramData%` 아래에 폴더를 만들 수 있어서, 미리 만든 폴더와 `goatgan.yaml`을 LocalSystem 서비스가 쓰게 되기 때문이에요.
* `service install`은 `goatgan.exe`와 그 폴더에도 같은 검사를 해요. 일반 사용자가 바꿀 수 있는 곳(예: `C:\` 아래에 만든 폴더는
  Authenticated Users에게 수정 권한이 상속돼요)에 있으면 거절하고, `C:\Program Files\goatgan`처럼 관리자만 바꾸는 폴더로 옮기라고 안내해요.
  * `icacls <폴더> /inheritance:r /grant:r ...(OI)(CI)...`를 폴더에만 실행해요. Windows가 상속 항목을 안에 있는
    `goatgan.yaml`, `data`, `logs`에 전파해요. `/T`를 붙이면 파일마다 상속이 끊긴 빈 DACL이 남아 서비스가 `goatgan.yaml`을
    읽지 못해요(`os error 5`).
* 콘솔에서 `goatgan service run`을 직접 실행하면 SCM 연결이 실패해요. 이때는
  "서비스 관리자가 실행해야 하는 명령이에요. 직접 실행은 `goatgan run`을 쓰세요"라고 안내하고 종료해요.
* 방화벽 규칙은 `install --open-firewall`일 때만 더해요. 없으면 규칙이 없다고 알려 주고, 콘솔에서 더할 수 있어요.
* **이벤트 로그**: `install`이 "응용 프로그램" 로그의 원본 `Goatgan`을 등록하고(레지스트리
  `HKLM\SYSTEM\CurrentControlSet\Services\EventLog\Application\Goatgan`, `EventMessageFile`은 goatgan.exe,
  `TypesSupported` 7), `uninstall`이 지워요.
  * 메시지 테이블은 `crates/goatgan-server/windows/eventlog.mc`예요. mc.exe가 만든 `eventlog.rc`·`MSG00001.bin`을 커밋해 두고
    `build.rs`(`embed-resource`)가 exe에 넣어요. 그래서 빌드에는 mc.exe가 필요 없고 rc.exe(MSVC)나 windres(mingw)만 있으면 돼요.
  * 메시지는 모두 `%1%0`이라 서비스가 쓴 문장이 그대로 보여요. 상세 로그는 파일 로그에 있고, 이벤트 로그에는 세 가지만 써요.

  | ID | 수준 | 언제 | 문장 |
  |---|---|---|---|
  | 1 | 정보 | 리스너를 잡고 `Running`을 알릴 때 | `Goatgan Repo started, listening on <주소> (configuration <경로>)` |
  | 2 | 정보 | 중지 요청을 받아 정상 종료했을 때 | `Goatgan Repo stopped` |
  | 3 | 오류 | 설정 오류, 포트 사용 중 등으로 끝날 때 | `Goatgan Repo stopped because of an error: <오류 원문>` |

  * 설정 파일 읽기 실패도 SCM에 `StartPending`을 알린 뒤에 처리해서, 서비스별 종료 코드 1로 `Stopped`를 보고해요.
    그래서 설정 오류에도 복구 동작(재시작)이 적용되고 이벤트 ID 3이 남아요.
  * 메시지 테이블을 고치면 `mc.exe -r . -h . eventlog.mc`로 두 파일을 다시 만들어요(`eventlog.h`는 지워요).
    `host/eventlog.rs`의 테스트가 커밋된 `MSG00001.bin`의 ID와 문장이 코드와 맞는지 확인해요.

### 8.5 배포 패키지

| 대상 | 형식 | 도구 | 하는 일 |
|---|---|---|---|
| Debian/Ubuntu | `.deb` | `cargo-deb` | 바이너리, unit 파일, 기본 설정 설치. 설치 시 활성화·시작, 업그레이드 시 재시작 |
| RHEL/Rocky | `.rpm` | `cargo-generate-rpm` | 위와 같음 |
| Windows | `.msi` | `cargo-wix` (WiX v3) | Program Files 설치, 서비스 등록·시작, 제거 시 서비스와 방화벽 규칙 해제(설정·데이터는 유지) |
| 공통 | `tar.gz` / `zip` | CI | 바이너리와 예시 설정. Linux·Windows는 `goatgan service install`로 직접 등록 |
| macOS | `tar.gz` | CI | Apple silicon·Intel 유니버설 바이너리. 서비스 등록 없이 터미널에서 직접 실행해요. 서명하지 않아요 |
| 컨테이너 | 이미지 | CI(docker) | Linux x86_64 바이너리와 Linux 기본 설정. `ghcr.io`와 릴리스의 `-image.tar.gz`(8.6) |

설정은 `crates/goatgan-server/Cargo.toml`의 `[package.metadata.deb]`, `[package.metadata.generate-rpm]`과
`crates/goatgan-server/wix/main.wxs`에 있고, 패키지에 들어가는 파일은 `packaging/` 아래에 있어요.

```
packaging/
├─ linux/goatgan.service   패키지용 unit (/usr/lib/systemd/system/goatgan.service)
├─ linux/goatgan.yaml      기본 설정 (/etc/goatgan/goatgan.yaml)
├─ debian/postinst       설정 권한, 데이터 폴더. systemd 처리는 cargo-deb가 끼워 넣어요
├─ debian/postrm         purge 때도 데이터를 남긴다는 안내
├─ rpm/*.sh              %post(데이터 폴더, 활성화·시작), %preun(중지·해제), %postun(업그레이드 재시작)
└─ windows/*.ps1         서비스·msi 통합 시험 (관리자 PowerShell, 아래 "Windows 통합 시험")
crates/goatgan-server/windows/
└─ eventlog.mc           이벤트 로그 메시지 (+ mc.exe 출력 eventlog.rc, MSG00001.bin, 8.4)
crates/goatgan-server/wix/
└─ main.wxs              MSI 정의
crates/goatgan-setup/      setup.exe: 설정 화면과 안에 담은 MSI
crates/goatgan-settings/   설치에서 묻는 설정의 규칙, 기본 설정 파일, 값 쓰기
```

**빌드**

```bash
# deb / rpm: 대상 배포판(또는 그보다 오래된 배포판)에서 빌드해요. 아래 "glibc" 참고.
cargo install cargo-deb cargo-generate-rpm
cargo build --release -p goatgan-server --bin goatgan
strip target/release/goatgan
cargo deb -p goatgan-server --no-build          # target/debian/goatgan_<버전>-1_<arch>.deb
cargo generate-rpm -p crates/goatgan-server     # target/generate-rpm/goatgan-<버전>-1.<arch>.rpm

# msi: Windows에서 WiX Toolset v3(candle, light)가 필요해요. 3.14.1 바이너리 zip(wix314-binaries.zip)을
# 풀어 둔 폴더 안 bin\ 에 candle.exe가 있게 하고 WIX 환경 변수로 그 상위 폴더를 가리켜요(관리자 권한 불필요).
cargo install cargo-wix
cargo build --release -p goatgan-server --bin goatgan
$env:WIX = "$env:LOCALAPPDATA\wix314"          # PowerShell
cargo wix -p goatgan-server --no-build           # target/wix/goatgan-server-<버전>-x86_64.msi

# setup.exe: GOATGAN_MSI의 msi를 담고 관리자 권한을 요청해요. 없이 빌드하면 화면만 볼 수 있어요.
$env:GOATGAN_MSI = "$PWD\target\wix\goatgan-server-<버전>-x86_64.msi"
cargo build --release -p goatgan-setup
```

* `cargo wix -i 0.1.1 -o <파일>`로 버전을 올린 msi를 하나 더 만들면 업그레이드를 시험할 수 있어요.
* exe 빌드에는 이벤트 로그 메시지 테이블을 넣는 rc.exe(Windows SDK)가 필요해요(8.4).
* Docker나 Podman이 있으면 macOS에서도 `rust:1` 같은 Linux 이미지 안에서 위 deb/rpm 명령을 그대로 실행하면 돼요.
* Debian 컨테이너 이미지의 `/usr/sbin/policy-rc.d`는 패키지가 서비스를 시작하지 못하게 막아요. 컨테이너에서 deb를 시험할 때는 지워요.

**코드와 패키지 파일을 맞추는 방법**: 패키지 파일은 저장소에 커밋해 두고, 테스트가 생성 코드와 비교해요
(`crates/goatgan-server/tests/packaging.rs`). 빌드 때 생성하지 않는 이유는 cargo-deb·cargo-generate-rpm·cargo-wix가
빌드 스크립트 출력 경로를 받지 못하고, 숨은 하위 명령은 패키지 빌드 전에 바이너리를 한 번 더 실행해야 해서예요.

* `packaging/linux/goatgan.service` = `systemd::packaged_unit_file()`. `service install`이 기본 경로로 만드는 unit과
  첫 줄 주석만 달라요. 포트와 `TimeoutStopSec`은 기본 설정에서 읽어요.
* `packaging/linux/goatgan.yaml` = `default_config_yaml("/var/lib/goatgan", ":8081")` (`service install`과 같음).
* MSI의 기본 설정은 `goatgan_settings::default_yaml("data", ":8081")`이에요. 상대 경로는 설정 파일 기준이라
  `%ProgramData%\Goatgan Repo\data`가 되고, `service install`이 쓰는 절대 경로와 같은 곳이에요.
* `wix/main.wxs`의 서비스 이름, 표시 이름, 설명, 계정, 지연 시작, 복구 동작(5초·5초·60초, 리셋 1일,
  비정상 종료 코드에도 적용), preshutdown 45초, 폴더 이름과 ACL, 이벤트 원본 레지스트리가 `windows::install`과
  같은지 문자열로 확인해요.
* `.gitattributes`가 `packaging/**`를 LF로 고정해요. Windows 체크아웃(`core.autocrlf=true`)에서도
  비교가 맞고, Windows에서 만든 deb의 스크립트도 LF여야 하기 때문이에요.

생성 코드를 바꾸면 테스트가 실패하면서 아래 명령을 안내해요. 실행하면 파일이 새로 써져요.

```bash
GOATGAN_BLESS=1 cargo test -p goatgan-server --test packaging
```

**Linux 패키지 동작**

| 시점 | deb | rpm |
|---|---|---|
| 설치 | `/usr/share/goatgan/goatgan.yaml`을 `/etc/goatgan/goatgan.yaml`로 복사(`root:root 0600`) → `/var/lib/goatgan` `0750` → 활성화·시작 | 같음 (설정 파일 권한은 rpm이 바로 정해요) |
| 업그레이드 | 설정은 건드리지 않음 → `restart`(멈춰 있으면 시작) | 수정한 설정은 유지(`%config(noreplace)`, 새 파일은 `.rpmnew`) → 실행 중이면 `try-restart`, 멈췄지만 활성화돼 있으면 `%post`가 시작 |
| 제거 | 중지·비활성화, 설정 파일은 남음(`remove`) | 중지·비활성화, 수정한 설정은 `.rpmsave`로 남음 |
| purge | 설정 삭제. **데이터는 남김** | 해당 없음 |

* deb의 설정 파일은 conffile이 아니에요. 처음 설치할 때 한 번 복사하고 그 뒤로는 관리자의 파일이라, 업그레이드가 설정 파일을 두고
  묻다가 멈추지 않아요. 새 기본값은 `/usr/share/goatgan/goatgan.yaml`에 있어요.

* rpm도 설치 때 활성화·시작해요(RHEL 계열은 보통 패키지 설치로 서비스를 켜지 않아요). 두 배포판에서 같은 절차로 운영하려는 것이고,
  실행 중인 systemd가 없으면(이미지 빌드, chroot) 활성화만 해요.
* 패키지는 방화벽을 건드리지 않아요. 다른 PC에서 접속하려면 콘솔 설정 화면의 방화벽에서 허용해요.
* 패키지로 설치하면 unit이 `/usr/lib/systemd/system`에 있어요. 이때 `goatgan service install`과
  `service uninstall`은 거부하고 패키지 관리자를 쓰라고 안내해요. `service status`는 패키지 unit도 읽어요.
  unit을 바꾸려면 `systemctl edit goatgan`(drop-in)을 써요.
* **glibc**: 바이너리는 빌드한 시스템의 glibc 버전을 요구해요. Debian trixie(glibc 2.41)에서 빌드한 rpm은
  Rocky 10에는 설치되지만 Rocky 9(glibc 2.34)에서는 의존성 오류가 나요. 지원할 가장 오래된 배포판에서 빌드해요.
  릴리스 빌드는 `cargo zigbuild`로 glibc 2.28을 대상으로 해요.

**릴리스 빌드** (`.github/workflows/release.yml`)

| 시작 | 하는 일 |
|---|---|
| `vX.Y.Z` 태그 푸시 | 태그와 `Cargo.toml` 버전이 같은지 확인하고 모든 파일을 빌드해 그 태그의 릴리스에 올려요. 릴리스가 없으면 만들어요 |
| Actions에서 "Run workflow"(태그 입력) | 그 태그의 소스로 다시 빌드해 기존 릴리스의 같은 이름 파일을 바꿔요 |
| 패키징 파일을 고친 PR | 모두 빌드만 하고 올리지 않아요 |

| 작업 | 러너 | 결과 |
|---|---|---|
| linux | ubuntu-latest | glibc 2.28 대상 바이너리, `.deb`, `.rpm`, `tar.gz`. Rocky Linux 8과 Debian 10 컨테이너에서 `--version`을 실행해 봐요 |
| windows | windows-latest | WiX 3.14.1 바이너리 zip으로 `.msi`, 그 msi를 담은 `setup.exe`, 그리고 `zip` |
| macos | macos-latest | `aarch64`·`x86_64` 빌드를 `lipo`로 합친 유니버설 바이너리 `tar.gz` |
| updates | ubuntu-latest | 플랫폼마다 서명한 업데이트 패키지 `.update`(14.2) |
| publish | ubuntu-latest | `SHA256SUMS`를 만들어 서명(`SHA256SUMS.sig`)하고 `gh release upload --clobber`로 올려요 |

* linux와 windows가 성공하면 게시해요. macos가 실패하면(호스팅 macOS 러너를 오래 받지 못하는 때가 있어요) macOS 파일만 빠진
  채로 게시하고 경고를 남겨요. 나중에 같은 태그로 "Run workflow"를 돌리면 모든 파일과 `SHA256SUMS`를 다시 만들어 바꿔요.

**Windows MSI 동작**

* `Program Files\Goatgan Repo\bin\goatgan.exe`를 설치하고 시스템 PATH에 추가해요.
* 서비스 `Goatgan`("Goatgan Repo")를 자동(지연 시작), `LocalSystem` 계정으로 등록하고, 인자는
  `service run --config "%ProgramData%\Goatgan Repo\goatgan.yaml"`이에요. 설치와 업그레이드가 끝나면 시작해요.
  시작에 실패해도(예: 포트 사용 중) 설치는 실패시키지 않아요.
* 지연 시작, 비정상 종료 코드에도 복구 적용, preshutdown은 `ServiceConfig`(MsiServiceConfig)로 설정해요.
* 복구 동작(재시작 5초·5초·60초, 리셋 1일)은 `InstallServices` 다음의 지연 커스텀 액션
  `"[SystemFolder]sc.exe" failure Goatgan reset= 86400 actions= restart/5000/restart/5000/restart/60000`로 설정해요.
  WiX 3.14의 `ServiceConfigFailureActions`는 동작을 문자열(`restart`)로 적어서 light가 ICE102 오류로 멈추기 때문이에요
  (MsiServiceConfigFailureActions 표는 숫자를 원해요).
* 이벤트 원본 `Goatgan`을 `service install`과 같은 레지스트리 키로 등록하고(`EventMessageFile`은 설치된 exe),
  제거할 때 지워요.
* `%ProgramData%\Goatgan Repo`의 권한은 상속을 끊고 SYSTEM·Administrators에만 모든 권한을 줘요
  (`MsiLockPermissionsEx`, SDDL `D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`). `service install`과 달리 이미 있던 폴더에도 이 권한을 적용해요.
  그 전에 지연 커스텀 액션 `GoatganTrustedFolder`(PowerShell `Get-Acl`의 SDDL)가 이미 있는 폴더, `goatgan.yaml`, `data`의 소유자가
  SYSTEM이나 Administrators인지 확인하고, 아니면 설치를 실패시켜요. 일반 사용자가 먼저 만든 폴더와 그 안의 `goatgan.yaml`을 믿지 않아요.
* 방화벽 규칙은 설치 때 더하지 않아요. 제거할 때(업그레이드는 빼고) 지연 커스텀 액션
  `"[SystemFolder]netsh.exe" advfirewall firewall delete rule name=Goatgan`으로 콘솔이나 `service install`이 더한 규칙을 지워요.
  규칙이 없어도 제거는 계속해요.
* 이 폴더는 영구 컴포넌트예요. 제거해도 설정, `data\`, `logs\`가 남아요. 업그레이드는 major upgrade(이전 버전 제거 후 설치)이고,
  같은 버전의 다른 패키지도 업그레이드로 처리해요.
* `goatgan.yaml`은 `InstallFiles` 다음의 지연 커스텀 액션 `goatgan write-config`가 써요. 파일이 있으면 아무것도 하지 않아서,
  업그레이드와 `goatgan update`의 `msiexec /i ... /qn`은 설정을 바꾸지 않아요. 값은 공개 속성으로 받아요.
  `GOATGAN_LISTEN`(포트 또는 host:port), `GOATGAN_URL`(`-`는 지움), `GOATGAN_DATA`, `GOATGAN_MODE`, `GOATGAN_CHECK`,
  `GOATGAN_REMOTE`, `GOATGAN_FIREWALL`, `GOATGAN_REPLACE`예요. 속성이 비면 기본값이거나 파일의 값 그대로예요.
* `GOATGAN_REPLACE=1`이면 준 값의 줄만 바꾸고 이전 파일을 `goatgan.yaml.bak`으로 남겨요.
* 파일에 서버가 모르는 키가 있으면 `GOATGAN_REPLACE`와 상관없이 그 키만 빼고 원본을 `goatgan.yaml.old`로 남겨요.
* `setup.exe`는 Windows Installer API로 설치·제거하며 진행률을 보여 줘요. 클린 설치와 데이터를 포함한 제거는
  `%ProgramData%\Goatgan Repo`와, 밖에 둔 데이터 폴더(`goatgan.db`가 있을 때)를 지워요. 외부 DB와 S3는 그대로예요.
* `GOATGAN_DATA`는 로컬 드라이브의 전체 경로여야 해요. 새 폴더와 빈 폴더는 SYSTEM·Administrators에만 권한을 줘요. 파일이 있는 폴더는
  `goatgan.db`가 있고 다른 사용자가 바꿀 수 없을 때만 쓰고, 아니면 설치를 실패시켜요.

**Windows 설치 프로그램** (`crates/goatgan-setup`)

* `goatgan-<버전>-windows-x86_64-setup.exe`는 MSI를 담은 GUI(egui, Direct3D)예요. 한국어와 영어이고 Windows 표시 언어를 따라요.
* 새 설치는 서버 설정 → 저장소와 업데이트 → 확인 순서로 묻고, 포트 사용 중, URL 형식, 폴더 경로를 화면에서 검사해요.
* 설정 파일이 있으면 묻지 않고 설치해요. 같은 버전이 설치되어 있으면 설정 유지와 다시 설정 중에서 골라요.
  더 새 버전이 있으면 설치하지 않아요.
* 설치는 `msiexec /qn`에 위 속성을 넘겨요. 로그는 `%TEMP%\goatgan-setup.log`예요.
* 업데이트 패키지(14.2)에는 setup.exe를 넣지 않아요. `goatgan update`와 원격 업데이트는 MSI를 써요.
* Windows Installer 5(Windows 7 / Server 2008 R2 이상)가 필요해요.

**Windows 통합 시험** (`packaging/windows/`): 관리자 PowerShell에서 실행하고 결과를 `target\windows-check\*.txt`에 남겨요.

* `service-check.ps1`: `service install --start --open-firewall` → `sc query` RUNNING → `/health` → `sc qc`(지연 자동 시작,
  `LocalSystem`, 따옴표 경로) → 방화벽 규칙 `Goatgan`이 설치한 exe를 가리킴 → 이벤트 ID 1 → 폴더 ACL(상속 끊김, SYSTEM·Administrators
  둘뿐이고 `goatgan.yaml`, `data`, `setup.code`까지 전파) → 복구 설정(레지스트리 `FailureActions`의 리셋 86400, 재시작
  5000·5000·60000, 비정상 종료 플래그, preshutdown 45000) → 느린 업로드 중 `service stop`(STOP_PENDING 동안 새 요청 거부,
  업로드는 201로 끝남) → 이벤트 ID 2 → 다시 시작해 올린 파일 해시 확인 → 프로세스 강제 종료 후 자동 재시작 →
  포트를 다른 소켓이 잡은 채 시작하면 이벤트 ID 3 후 포트를 풀면 복구 동작으로 다시 실행 → `uninstall`(서비스·이벤트 원본·방화벽 규칙 삭제,
  설정·데이터 유지).
* `msi-check.ps1`: 새 설치(`Program Files\Goatgan Repo\bin`, 시스템 PATH, 서비스 Running, `/health`, 지연 시작·복구·preshutdown,
  ACL, 이벤트 원본, 이벤트 ID 1) → `goatgan.yaml`의 `listen`을 고침 → 버전을 올린 msi 설치(major upgrade, 제품 항목 1개,
  `goatgan.yaml` 유지, 고친 설정으로 응답) → 제거(서비스·exe·PATH·이벤트 원본·제품 항목 삭제, `goatgan.yaml`·`data\goatgan.db`·
  `logs\` 유지) → `GOATGAN_*` 속성으로 설치 → `GOATGAN_REPLACE=1`로 다시 설치.

### 8.6 컨테이너 이미지

릴리스에서 만든 Linux 바이너리를 다시 빌드하지 않고 그대로 담아요. 그래서 tar.gz·deb·rpm과 같은 바이너리예요.
`packaging/docker/Dockerfile`이 정의하고, 예시는 `examples/compose/compose.yaml`이에요.

* 바탕은 `gcr.io/distroless/cc-debian12:nonroot`(glibc 2.36, CA 인증서 있음, 셸 없음)예요. 사용자는 65532예요.
* 설정은 deb·rpm과 같은 `packaging/linux/goatgan.yaml`을 `/etc/goatgan/goatgan.yaml`로 넣어요. 데이터는 `VOLUME /var/lib/goatgan`,
  포트는 8081이에요. 바꾸려면 설정 파일을 마운트하거나 `GOATGAN_*` 환경 변수(`GOATGAN_LISTEN`, `GOATGAN_NETWORK_MODE`,
  `GOATGAN_STORAGE_TYPE` 등)를 써요. `tests/packaging.rs`가 Dockerfile의 볼륨·포트가 이 설정과 맞는지 확인해요.
* 로그는 stderr로 나가서 `docker logs`로 봐요. `docker stop`의 SIGTERM으로 정상 종료(8.2)해요. 기다리는 시간은 `server.shutdownTimeout`보다 길게 둬요.
* `HEALTHCHECK`는 `goatgan healthcheck`예요. 셸과 curl이 없는 이미지라 바이너리가 직접 `http://127.0.0.1:<server.listen 포트>/health`를 불러요.
  첫 관리자를 만들기 전에도 `/health`는 응답해요.
* 첫 관리자: `docker compose exec goatgan goatgan setup`, 또는 로그에 나오는 설정 코드로 콘솔 첫 화면(4.5)에서 만들어요.
* 이미지는 `GOATGAN_INSTALL=container`를 넣어요. 이 값이 있으면 설치 방식이 `container`(14.3)이고, `service install`은 거절하고,
  `goatgan update`와 원격 업데이트는 `wrong_install`로 거절해요. 업데이트는 새 버전 태그의 이미지로 컨테이너를 다시 만드는 거예요.
* release.yml의 Linux 작업이 이미지를 만들어 띄운 뒤 `HEALTHCHECK`가 `healthy`가 되는지 확인하고, `docker save` 결과를
  `goatgan-<버전>-linux-x86_64-image.tar.gz`로 릴리스에 올려요(`SHA256SUMS` 서명에 들어가요). 릴리스가 게시되면 `ghcr.io/konnacoffe/goatgan:<버전>`으로
  올리고, 태그 push일 때만 `latest`도 옮겨요.
* 망분리망에서는 이미지 tar를 `docker load`로 넣거나, Goatgan의 docker hosted 저장소(3.6)에 올려 두고 받아요.
* arm64 이미지는 없어요. Linux 릴리스 바이너리가 x86_64뿐이에요.

### 8.7 seed: 저장소·사용자·권한·토큰을 한 번에

설치를 자동화할 때 저장소, 사용자, 저장소 권한, 토큰을 파일 하나로 만들어요. 코드는 `src/ops/seed.rs`, 시험은 `tests/seed.rs`예요.

```yaml
repositories:                    # 설정 파일의 repositories와 같은 모양
  - { name: libs, format: maven2, kind: hosted }
  - { name: central, format: maven2, kind: proxy, proxy: { url: "https://repo1.maven.org/maven2/" } }
  - { name: public, format: maven2, kind: group, group: { members: [libs, central] } }
users:
  - name: ci
    role: deployer                       # 기본 reader
    email: ci@example.local              # 선택. displayName도 받아요
    password: { env: SEED_CI_PASSWORD }  # 또는 { file: /run/secrets/ci } (첫 줄)
    permissions: { libs: write, central: read }
tokens:
  - { user: ci, name: nightly, scopes: [read, "repo:libs:write"], expiresInDays: 90, keep: true }
```

```
goatgan seed --config goatgan.yaml --file seed.yaml [--dry-run] [--tokens-out tokens.env]
POST /api/admin/seed[?dryRun=true]        (admin 역할만, 본문은 같은 YAML이나 JSON)
```

* 이름이 이미 있는 것은 건너뛰고 고치지 않아요. 토큰은 같은 사용자에게 같은 이름의 토큰이 있으면 있는 거예요. 있는 사용자의 `permissions`도 건너뛰어요.
  그래서 같은 파일을 몇 번 돌려도 돼요.
* 먼저 파일 전체를 확인해요: 이름 규칙, 포맷, 역할, 비밀번호 규칙(4.3), 권한 값, 권한·그룹 멤버·토큰 스코프가 가리키는 저장소와 토큰의 사용자가
  DB나 파일 안에 있는지. 하나라도 틀리면 모든 문제를 한 번에 알려 주고(`bad_request`) 아무것도 만들지 않아요.
* 만드는 순서는 저장소(그룹은 마지막) → 사용자와 그 권한 → 토큰이에요. 만들 때만 알 수 있는 오류(룰 덮어쓰기 등)는 그 항목만 `failed`이고,
  그것에 기대는 항목(그 멤버를 가진 그룹, 그 사용자의 권한과 토큰)은 `skipped`예요. 결과는 항목마다 `{ kind, name, outcome, reason?, token? }`이에요.
  `outcome`은 `created`, `skipped`, `failed`, `--dry-run`이면 `wouldCreate`예요.
* 비밀번호를 파일에 직접 쓰지 않아요. `goatgan seed`는 `env`나 `file`만 받아요. REST는 서버의 환경 변수·파일이 호출한 사람의 것이 아니라서
  `{ value }`만 받아요.
* 토큰 값은 한 번만 나와요. `--tokens-out`이 있으면 `GOATGAN_TOKEN_<사용자>_<이름>=값` 줄로 그 파일에 쓰고(Linux·macOS 권한 0600) 출력에서 빼요.
  없으면 결과 JSON에 들어가요. REST는 응답에 들어가요.
* `goatgan seed`는 서버가 꺼져 있을 때 써요(번들과 같은 `goatgan.lock`, 9.4). 서버가 돌고 있으면 REST를 써요. 실패한 항목이 있으면 0이 아닌 코드로 끝나요.
* 감사 기록은 항목마다 원래 동작의 이름(`repo.create`, `user.create`, `perm.set`, `token.create`)이고, 사용자는 `cli`나 호출한 관리자예요.
* 설정 파일의 `repositories`도 시작할 때마다 같은 코드로 적용해요(사용자 `config`). 없는 이름만 만들고 있는 저장소는 건너뛰어요. 그래서 설정 파일에 있는 저장소를 지우면 다음 시작 때 빈 저장소로 다시 만들어져요.
  설정 파일에는 비밀값을 두지 않으려고 사용자·토큰은 seed 파일에만 있어요.

## 9. 망분리 이송 번들

외부망 Goatgan 서버에서 받아 둔 파일을 번들 파일로 내보내고, USB 같은 매체로 옮겨 내부망 Goatgan 서버에서
가져와요. 가져온 뒤에는 같은 경로(`/repository/{repo}/{path}`)로 바로 받을 수 있어요.

### 9.1 형식 (버전 1)

번들은 하나 이상의 **파트**예요. 파트는 압축하지 않은 tar 파일이에요. jar, tgz, nupkg는 이미 압축돼 있어서
다시 압축해도 크기는 거의 그대로이고 CPU만 써요.

```
weekly.part001.tar            파트가 하나면 weekly.tar
├── goatgan-bundle.json         첫 항목. 번들 전체의 manifest (이 파트 번호만 다름)
├── blobs/<sha256>            내용 하나에 한 번만
└── ...
```

`goatgan-bundle.json`:

| 필드 | 뜻 |
|---|---|
| `format`, `version` | `"goatgan-bundle"`, `1`. 다른 값이면 가져오기를 거절해요 |
| `id` | 번들 id. 모든 파트가 같아요. 다른 번들의 파트가 섞이면 그 파트를 건너뛰고 오류로 알려요 |
| `createdAt` | 만든 시각(Unix 초). 다음 증분 내보내기의 `since`로 써요 |
| `source` | `{ server, goatgan }`: 내보낸 서버의 `server.baseUrl`과 goatgan 버전 |
| `filter` | `{ repos, prefix, since }`: 내보낼 때 준 범위 |
| `part`, `parts` | 이 파트 번호(1부터)와 파트 목록 `[{ file, blobs, bytes }]` |
| `repositories` | `[{ name, format, kind }]`: 담긴 저장소 |
| `files` | `[{ repo, path, sha256, size, origin, at, part, etag?, lastModified? }]` |

* 같은 내용(sha256)은 저장소와 경로가 달라도 한 번만 담아요. 파일 항목의 `part`가 내용이 든 파트예요.
* manifest를 파트마다 넣어서 어느 파트로 시작해도 전체를 알 수 있어요. 파일 10만 개면 파트마다 수십 MB가 늘어요.
* `splitSize`를 주면 tar 헤더와 manifest까지 세어 파트가 그 크기를 넘지 않게 나눠요(FAT32 USB는 `4000M`).
  한 내용이 그보다 크면 그 내용만 담은 파트가 크기를 넘어요.
* 내보내기 결과에 파트 파일마다 크기와 sha256을 줘요. 옮긴 뒤 `sha256sum`으로 맞춰 볼 수 있어요.
  가져오기는 어차피 내용마다 sha256을 다시 확인해요.
* `origin`과 `at`은 내보낸 서버의 값이에요(`upload`, `proxy`, `import`, 받은 시각). proxy 캐시는 upstream의
  `ETag`·`Last-Modified`도 담아요. 내부망 proxy가 upstream에 닿을 때 다시 받지 않고 304로 확인할 수 있어요.

### 9.2 내보내기

* 범위: 저장소(빼면 group을 뺀 전체), 경로 접두사, `since`(그 시각 이후에 받은 파일만, 증분 이송).
  `since`는 Unix 초, `2026-11-01`, `2026-11-01T09:00:00+09:00`(시간대가 없으면 UTC), `7d`·`12h` 같은 나이를 받아요.
* group은 파일을 갖지 않아서 내보낼 수 없어요(`bad_request`). 멤버를 고르면 돼요.
* 블롭 저장소에서 내용이 사라진 파일은 빼고 결과의 `missing`에 적어요. 읽은 내용이 sha256과 다르면 내보내기를 멈춰요.
* 쓰는 동안은 `<파일>.partial`로 쓰고 다 쓰면 이름을 바꿔요. 취소하거나 실패하면 이번에 쓴 파일을 모두 지워요.
  같은 이름의 번들이 이미 있으면 덮어쓰지 않고 `conflict`예요.
* 블롭은 `BlobStore::open`으로만 읽어요. 블롭 저장소가 로컬이든 S3든 그대로 동작해요.

### 9.3 가져오기

저장소 대응: 번들의 저장소는 이름이 같은 내부 저장소로 가요. `map`으로 다른 이름에 넣을 수 있어요.
**대상 저장소의 종류를 따라요.**

| 대상 | 저장 방식 |
|---|---|
| hosted | 업로드처럼 저장해요(origin `import`). redeploy 룰을 따르고, 끝난 뒤 포맷 훅으로 메타데이터를 다시 만들어요 |
| proxy | 캐시로 넣어요(origin `proxy`). 방금 upstream에서 받은 것처럼 만료 시각을 룰로 새로 정해요 |
| 없음 | `create`면 같은 포맷의 **hosted**로 만들어요. 아니면 시작 전에 `bad_request`로 알려요 |
| group, 포맷이 다른 저장소 | 시작 전에 `bad_request` |

이렇게 정한 이유: 내부망에는 upstream이 없는 경우가 많아요. 그래서 새로 만들 때는 upstream 주소가 필요 없는
hosted가 맞아요. 반대로 외부망과 같은 구성(proxy + group)을 미리 만들어 둔 사이트는 proxy 캐시로 넣어야
클라이언트 설정과 group 순서가 그대로 유지돼요. 그래서 고르는 옵션을 두지 않고 대상 저장소의 종류로 정해요.
proxy 캐시는 오프라인 모드에서 만료돼도 그대로 제공돼요(3장).

처리 순서:

1. 첫 파트(어느 파트든)의 manifest를 읽고, 나머지 파트가 같은 폴더에 있는지 확인해요. 없으면 시작하지 않아요.
2. 파일마다 대상에 같은 내용이 이미 있으면 `unchanged`로 세고 건너뛰어요. hosted 대상에서 포맷이 스스로 만드는
   메타데이터(`Format::regenerated`: maven-metadata.xml과 그 체크섬, NuGet `index.json`)는 `regenerated`로 세고
   넣지 않아요. 넣어도 훅이 바로 다시 만들어서, 다시 가져올 때마다 바뀐 것으로 보이기 때문이에요.
3. 파트를 순서대로 읽으며 필요한 내용만 임시 파일로 받아 sha256과 크기를 확인해요. 다르면 그 내용을 쓰는 파일을
   모두 `failed`("does not match its sha256")로 세요. 다른 파트와 파일은 계속 가져와요.
4. hosted는 `Service::put_spooled`(redeploy 룰 적용, 막히면 `denied`), proxy는 `Service::put_cached`로 저장해요.
5. 끝나면(취소돼도) hosted 대상마다 `after_bulk`로 `Format::on_changed`를 아티팩트 폴더마다 한 번 돌려요.
   Maven은 내부에 원래 있던 버전까지 합쳐 maven-metadata.xml을 다시 만들어요.

결과 요약: `{ bundle, source, createdAt, files, imported, unchanged, denied, regenerated, failed, created, repos: { 대상: { from, kind, ... } }, errors }`.
`errors`는 처음 20개만 담아요.

알아 둘 점:

* npm: proxy에서 받은 packument에는 upstream의 모든 버전이 들어 있어요. 내부망에서는 응답할 때 저장소에 있는
  tarball의 버전만 남겨요(hosted는 항상, proxy는 오프라인일 때, 3장 npm). 그래서 `npm install`이 번들에 든 버전
  안에서 범위를 풀고, `latest`는 남은 버전 중 가장 높은 정식 버전이 돼요.
  가져올 때 한 번 줄여 저장하지 않고 응답할 때 줄이는 이유:
  * 저장된 packument가 번들의 바이트와 같아서 같은 번들을 다시 가져오면 `unchanged`예요.
  * 다음 증분 번들에 tarball만 있고 packument가 없어도(외부망 packument가 TTL 안이라 다시 받지 않은 경우)
    그 버전이 바로 보여요. 가져올 때 줄였다면 그 버전 정보는 이미 버려져 다시 찾을 수 없어요.
  * 내부망 proxy가 나중에 온라인이 되면 줄이지 않은 원래 문서로 돌아가요.

  비용은 packument 요청마다 tarball 목록 조회 한 번이고, 줄인 결과는 문서 캐시에 남아요.
* proxy 대상에 다른 내용이 있으면 번들의 것으로 바꿔요(캐시 갱신). redeploy 룰은 hosted 대상에만 적용해요.

### 9.4 진입점

* 콘솔 명령 `bundle.export`, `bundle.import`, `bundle.list`, `bundle.delete`와 같은 동작의 관리 REST
  (`/api/admin/bundles…`, [control-ui.md](control-ui.md) 4.4). 내보내기와 가져오기는 작업 실행기에서 돌아서
  `jobs` 주제로 진행률이 보이고 취소할 수 있어요. 서버의 번들 폴더는 `<data.dir>/bundles`예요.
  내보낸 파트는 결과의 `url`(`GET /api/admin/bundles/{file}`)로 내려받고, 내부망에서는 `PUT`으로 올린 뒤
  `bundle.import { file }`로 가져와요. 올린 파트는 다 가져오면 지우고 작업 결과와 감사 기록만 남겨요. 서버의 다른 폴더에 있는 번들은 `{ path }`(절대 경로)로 가져와요.
* 서버가 꺼져 있을 때 쓰는 명령:

  ```bash
  goatgan bundle export --config goatgan.yaml --repo maven-central --since 7d --split-size 4000M --out /media/usb
  goatgan bundle import --config goatgan.yaml /media/usb/goatgan-bundle-20261125-093000.part001.tar --create
  ```

  DB와 블롭 저장소를 직접 열고, 진행률은 stderr에, 결과 JSON은 stdout에 써요. 감사 기록 사용자는 `cli`예요.

동시 사용 막기: 서버는 실행하는 동안 `<data.dir>/goatgan.lock`에 배타 잠금(`File::try_lock`, Linux·macOS는 flock,
Windows는 LockFileEx)을 쥐고 있어요. CLI는 같은 잠금을 잡지 못하면 "in use by a running Goatgan server"로
멈춰요. 잠금은 프로세스가 죽으면 OS가 풀어서 남은 잠금 파일 때문에 막히는 일은 없어요. 서버가 돌고 있을 때는
콘솔이나 REST로 하면 돼요.

### 9.5 왕복 시나리오 테스트 (`tests/bundle.rs`)

* 외부망 서버: maven2 hosted(`releases`), raw hosted(`files`, 같은 내용 두 경로), maven2 proxy(`central`), npm proxy(`npmjs`)를
  채우고 REST로 `splitSize: 12k` 내보내기 → 파트 여러 개, 내용은 한 번씩, 내려받은 파일의 크기·sha256 일치.
* 내부망 서버(오프라인, upstream 없음): `releases` hosted에는 다른 내용의 1.0 jar와 0.9가 이미 있고 `central`은 proxy.
  파트를 `PUT`으로 올리고 두 번째 파트를 지정해 `create: true`, `map: { npmjs: npm-local }`로 가져오기 →
  모든 파일이 외부망과 같은 바이트, 1.0 jar만 `denied`로 내부 것 유지, maven-metadata.xml에 0.9·1.0·1.1,
  `central`은 proxy 캐시로 오프라인 제공, npm은 hosted에서 packument와 tarball 제공.
* 같은 번들을 다시 가져오면 `imported` 0.
* 증분: `since: 첫 번들 createdAt + 1` → 새 파일 하나만. 범위에 파일이 없으면 `not_found`, 같은 이름은 `conflict`.
* 파트 하나의 블롭을 1바이트 망가뜨리면 그 내용의 파일만 `failed`, 나머지는 들어가요.
* npm(`npm_round_trip_lists_only_bundled_versions`): upstream에 1.0.0, 1.1.0, 1.2.0, 2.0.0-rc.1(`next`)이 있고
  외부망 proxy는 packument와 1.0.0·1.1.0 tarball만 받음. 외부망 응답은 네 버전 그대로. 내부망(오프라인)에서
  proxy `npmjs`, 그 위 group `npm-all`, 새로 만든 hosted `npm-local` 모두 1.0.0·1.1.0만 보이고 `latest`는 1.1.0,
  `next`와 빠진 버전의 `time`은 없음. 다시 가져오면 `imported` 0. 실제 npm CLI가 있으면
  `npm install goatgan-demo` → 1.1.0. 외부망에서 1.2.0 tarball만 더 받아 증분 번들(파일 1개)을 proxy에 가져오면
  1.2.0이 보이고 `latest`가 1.2.0, `npm install goatgan-demo@^1` → 1.2.0.
* CLI: 서버가 돌 때 `bundle export`가 잠금으로 거절, 서버를 멈춘 뒤 내보내기 → 새 데이터 폴더로
  `--create --map releases=maven-releases` 가져오기 → 서버를 켜서 내용과 maven-metadata.xml 확인.

## 10. 정리 정책, 블롭 GC, 지표

### 10.1 정리 정책

저장소 설정의 `cleanup`에 둬요. 콘솔 `repo.update`, REST `PUT /api/admin/repos/{name}`, 설정 파일의 `repositories`로 정해요.
규칙은 여러 개를 같이 쓸 수 있고, 파일 하나라도 어느 규칙에 걸리면 지워요. 0이나 빈 값은 그 규칙을 끄는 거예요.

```yaml
repositories:
  - name: maven-central
    format: maven2
    kind: proxy
    proxy: { url: "https://repo1.maven.org/maven2/" }
    cleanup:
      unusedDays: 180     # 180일 동안 아무도 받지 않은 캐시 파일
      maxSize: 200G       # 넘으면 가장 오래 안 쓴 것부터 지워 200G 이하로
      every: 24h          # 하루에 한 번 저절로. 비우면 손으로만
  - name: maven-snapshots
    format: maven2
    kind: hosted
    cleanup: { keepSnapshots: 3, every: 24h }   # SNAPSHOT 버전마다 최근 빌드 3개만
```

| 규칙 | 적용 저장소 | 기준 |
|---|---|---|
| `unusedDays` | proxy | `assets.last_accessed_at`(마지막으로 받거나 저장한 시각)이 N일보다 오래된 파일 |
| `maxSize` | proxy | 저장소 파일 크기 합이 넘으면 `last_accessed_at`이 오래된 순서로 지워 그 이하로 맞춰요. `10G`, `500M`, 바이트 수 |
| `keepSnapshots` | hosted, proxy | `Format::snapshot_build`가 같은 시리즈로 묶는 빌드 중 최근 N개만 남겨요. 지금은 maven2만 답해요 |
| `every` | 위 규칙이 있는 저장소 | 주기 실행 간격(`24h`, `30m`). 1초보다 짧으면 거절해요 |

* **hosted에는 `keepSnapshots`만**: hosted 파일은 원본이에요. npm packument, Cargo index 파일, NuGet 문서처럼 지우면 다시 만들
  수 없는 파일이 있어서 "오래 안 받음"이나 용량 기준으로 지우면 패키지가 망가져요. proxy 캐시는 지워도 다음 요청 때 upstream에서
  다시 받아요(오프라인이면 404가 되니 망분리 내부망 proxy에는 쓰지 않는 게 맞아요). group은 파일이 없어서 정책을 둘 수 없어요.
  맞지 않으면 저장 때 `bad_request`예요.
* **Maven 스냅숏 빌드**: `<artifact>/<base>-SNAPSHOT/<artifact>-<base>-<yyyyMMdd.HHmmss>-<번호>[-분류자].<확장자>`가 한 빌드예요.
  체크섬 파일도 그 빌드에 들어가요. 빌드 순서는 시각, 그다음 번호예요. 비고유 스냅숏(`lib-1.0-SNAPSHOT.jar`)과
  `maven-metadata.xml`은 대상이 아니에요. 지운 뒤에는 `on_changed`가 아티팩트 폴더마다 한 번 돌아 `maven-metadata.xml`을
  다시 만들어요. 버전 폴더의 `maven-metadata.xml`(클라이언트가 올린 것)은 그대로 둬요. 최신 빌드가 남아 있어서 해석은 같고,
  `snapshotVersions`에 지운 빌드가 남을 수 있어요.
* **미리보기 먼저**: 미리보기(`cleanup.preview`, `?dryRun=true`)는 지울 파일 수와 크기를 규칙별로, 처음 20개 경로와 함께 돌려줘요.
  아무것도 지우지 않고 감사 기록도 남기지 않아요. 저장하지 않은 정책을 인자로 줘서 먼저 볼 수도 있어요.

  ```json
  { "repo": "maven-central", "policy": { "unusedDays": 180, "maxSize": "200G" },
    "stored": { "files": 120000, "bytes": 260000000000 },
    "remove": { "files": 41000, "bytes": 71000000000 },
    "unused": { "files": 39000, "bytes": 52000000000 }, "snapshots": { "files": 0, "bytes": 0 },
    "maxSize": { "files": 2000, "bytes": 19000000000 }, "sample": ["org/…/x-1.0.jar", "…"] }
  ```

* **실행**: 작업 실행기에서 돌아요(`cleanup.run`, 진행률·취소). 계획을 새로 세운 뒤, 200개씩 저장소 락을 잡고 지워요. 파일마다
  블롭 락 안에서 DB를 다시 확인해서 계획 뒤에 바뀐 파일(다른 내용으로 교체, 그 사이 다운로드, 이미 삭제)은 `skipped`로 남겨요.
  hosted는 끝나면(취소돼도) 지운 경로로 `Format::on_changed`를 아티팩트 폴더마다 한 번 돌려요.
  결과: `{ repo, removed, bytes, skipped, unused, snapshots, maxSize, cancelled }`.
* **주기 실행**: 유지 관리 루프가 1초마다 `every`가 지난 저장소를 찾아 작업을 시작해요(감사 사용자 `system`). 마지막 실행 시각은
  감사 로그의 `cleanup.run`에서 읽어서 서버를 다시 켜도 일정이 이어져요. 한 번도 돈 적이 없으면 바로 돌아요. 손으로 돌린 것도
  마지막 실행으로 쳐요. 같은 저장소의 정리가 이미 돌고 있으면 `conflict`예요.
* 메모리: 지울 파일 목록(파일당 경로와 해시)을 작업 동안 들고 있어요. 수십만 개면 수십 MB예요.

### 10.2 접근 시각 묶어서 쓰기

정리 정책은 `assets.last_accessed_at`을 봐요. 저장할 때와 proxy 304 재확인 때뿐 아니라 읽을 때도 이 값을 바꿔요.
읽을 때마다 바로 쓰면 캐시 히트마다 SQLite 쓰기가 하나씩 생겨서, 메모리에 모았다가 묶어서 써요.

* 파일을 내보낼 때(`Service::open_asset`) `(asset id, 지금)`을 메모리 맵에 넣어요. 같은 파일은 한 칸이에요.
* 유지 관리 루프가 `maintenance.accessFlush`(기본 30초)마다 한 트랜잭션으로 써요. `last_accessed_at < ?` 조건이라
  더 새로운 값(그 사이 다시 받은 파일)을 되돌리지 않아요. 쓰기에 실패하면 맵에 되돌려 놓고 다음에 다시 써요.
* 종료할 때 진행 중 요청이 끝난 뒤 한 번 더 써요. 프로세스가 죽으면 마지막 30초 분량을 잃는데, 정리 정책에서 그 파일이
  조금 더 오래돼 보일 뿐이에요.
* 정리 계획을 세우기 전에 먼저 비워요. 계획 뒤 실행 전에 받은 파일은 맵에 남아 있어서 실행이 건너뛰어요.

### 10.3 블롭 GC

`ref_count`가 0인데 남은 블롭, DB가 모르는 저장소 파일, 오래된 임시 파일을 회수해요. 블롭 저장소는 `BlobStore` trait으로만
다뤄서 로컬과 S3에서 같은 코드가 돌아요. 1, 2, 4단계는 storage마다 차례로 돌고(그 storage의 `blobs` 행과 목록만 맞춰 봐요),
결과는 모두 더해요. `missingSample`에서 `default`가 아닌 storage의 블롭은 `<storage>/<sha256>`이에요.

| 단계 | 하는 일 |
|---|---|
| 1. 참조 수 | `blobs.ref_count`와 실제 `assets` 수가 다르거나 0인 행을 찾아요. 블롭 락 안에서 다시 세어 고치고, 0이면 행과 내용을 지워요(`unreferenced`). 다르기만 하면 맞춰요(`refsFixed`) |
| 2. 저장소 대조 | `BlobStore::list`로 1000개씩 id 순서로 읽고, 같은 id 범위의 DB 행과 맞춰 봐요. 저장소에만 있으면 `stray`(지움), DB에만 있으면 `missing`(보고만) |
| 3. 스풀 | `data.dir/tmp`에서 `spoolMaxAge`(기본 24시간)보다 오래된 파일(업로드·반입·OCI 세션 잔여물) |
| 4. 저장소 임시 파일 | `BlobStore::clean_temp`. 로컬은 `blobs/tmp`의 `put-*`·`move-*`. S3는 없음 |

**업로드와 동시에 돌아도 안전한 이유**

* 내용을 저장하고 참조를 더하는 모든 경로(`Service::record`: 업로드, proxy 수신, 반입, 번들, 포맷 훅 쓰기 / OCI cross-mount)는
  `blob_lock` 안에서 `put_file`과 `upsert_asset`을 한 번에 해요. 참조를 빼고 내용을 지우는 경로도 같은 락 안이에요.
* 저장소 삭제(`Service::purge_repo`)도 행 삭제와 내용 삭제(`drop_blob`)를 같은 블롭 락 안에서 해요. 그 사이에 같은 내용의
  업로드가 중복 제거로 그 블롭을 참조해도 내용이 지워지지 않아요. `deleting_a_repository_never_takes_content_another_upload_uses`가
  파일 300개짜리 저장소를 지우는 동안 같은 내용을 다른 저장소에 올려 확인해요.
* GC는 후보를 락 없이 찾고, 하나씩 지우기 직전에 락을 잡고 DB를 다시 봐요. 쓰는 쪽이 먼저 끝났으면 행이 있어서 남기고,
  나중에 시작하면 내용을 다시 저장해요(로컬은 없으면 rename, S3는 없으면 PUT). 그 사이에 반쪽 상태가 없어요.
* 먼저 읽고 나중에 쓰는 트랜잭션(`upsert_asset` 등)은 모두 `BEGIN IMMEDIATE`로 시작해서 처음부터 쓰기 잠금을 기다려요(`Db::write_tx`).
  지연(DEFERRED) 모드로 시작하면 첫 읽기와 첫 쓰기 사이에 다른 연결이 쓰기를 커밋할 때 SQLite가 busy timeout 없이 바로
  `BUSY_SNAPSHOT`(517, "database is locked")으로 실패해서, 업로드 중에 감사 기록 같은 다른 쓰기가 겹치면 업로드가 500이 될 수 있어요.
  DB 서버에서는 같은 트랜잭션이 프로세스 안의 잠금으로 차례를 기다려요(7.5).
* 읽는 쪽은 자산이 가리키는 블롭만 열어요. GC는 자산이 가리키는 블롭을 지우지 않아요.
* `minAge`(기본 1시간)보다 새 저장소 파일은 DB에 없어도 남겨요(`young`). 이 서버의 쓰기는 락으로 충분하지만, 저장소에 바깥에서
  복사해 넣는 중인 파일(로컬→S3 이전 등)을 보호해요. **같은 버킷 접두사를 두 서버가 함께 쓰면 안 돼요.** 서로의 블롭을 모르는
  내용으로 보고 지워요.
* `missing`은 고칠 수 없어서 경로 20개와 함께 보고만 해요(`goatgan_gc_missing_blobs`). proxy 파일이면 그 자산을 지워 다시 받게 하면 돼요.
* 동시성 테스트(`gc_during_uploads_keeps_every_upload`)는 `minAge: 0s`로 GC 10번과 업로드 160개(같은 내용 반복 포함)를 겹쳐
  돌리고 모든 파일의 내용을 확인해요.

**GC가 쓰는 `BlobStore` 기능**: `list(after, limit)`은 id 오름차순으로 `{ sha256, size, modified }`를 돌려줘요. 로컬은 `<ab>/<cd>/`
폴더를 이름 순서로 훑고, S3는 키 사전순이 곧 id 순서라 `list_with_offset`을 써요(접두사 아래 다른 키는 건너뛰어요).
`clean_temp(older_than)`은 기본 구현이 아무것도 하지 않아요. S3의 끝나지 않은 멀티파트 업로드는 목록에 안 나와서, 버킷 수명 주기
규칙 `AbortIncompleteMultipartUpload`로 지워요.

```yaml
maintenance:
  accessFlush: 30s
  gc:
    every: 24h          # 비우면 손으로만 (기본)
    minAge: 1h
    spoolMaxAge: 24h
```

* 진입점: 콘솔 `gc.run { dryRun? }`, REST `POST /api/admin/gc?dryRun=true&wait=true`. 미리보기도 작업으로 돌아요(S3 목록이 오래
  걸릴 수 있어서). 미리보기는 세기만 하고, 저장소 임시 파일(4단계)은 세지 않아요. 이미 돌고 있으면 `conflict`예요.
* 결과: `{ dryRun, scanned, refsFixed, unreferenced, unreferencedBytes, stray, strayBytes, young, missing, missingSample?,
  spoolFiles, spoolBytes, tempFiles, tempBytes, reclaimedBytes, cancelled }`.
* 감사: `gc.run`, 대상은 빈 값(미리보기는 `dry-run`). 주기 실행의 마지막 시각도 여기서 읽어요(미리보기는 치지 않아요).

### 10.4 Prometheus 지표 (`GET /metrics`)

텍스트 형식(0.0.4)이에요. 지표 크레이트를 쓰지 않고 직접 써요. 내보내는 묶음이 정해져 있고 대부분 서버가 이미 들고 있는 상태
(DB, 작업 목록, 네트워크 상태)를 긁을 때 읽어서, 레지스트리가 필요한 곳은 요청 카운터뿐이에요. 직접 쓰면 새 의존성이 없고
(`prometheus`는 protobuf 기본 기능, `prometheus-client`는 derive 매크로 크레이트를 끌어와요) 200줄 정도예요.

**접근**: 기본은 admin 역할 사용자만이에요(비밀번호 또는 `goatgan_` 토큰, Basic이나 Bearer). 지표는 아무것도 바꾸지 않아서 토큰
스코프는 따지지 않아요. 수집기에는 admin 사용자의 `read` 스코프 토큰을 권해요(Prometheus `authorization: { credentials: goatgan_… }`).
저장소 이름과 사용량이 다 보이므로 일반 사용자 토큰은 `403`, 인증이 없으면 `401`이에요. 수집기가 믿을 수 있는 망에 있으면
`metrics.anonymous: true`로 인증 없이 열 수 있어요.

| 지표 | 종류 | 레이블 | 뜻 |
|---|---|---|---|
| `goatgan_requests_total` | counter | `repo`, `outcome` | 저장소 요청 수. `outcome`은 콘솔과 같은 `hit`, `fetch`, `stale`, `miss`, `upload`, `error` |
| `goatgan_request_duration_seconds` | histogram | `repo` | 응답 시간. 버킷 5ms~60s |
| `goatgan_response_bytes_total` | counter | `repo` | 응답 바이트 |
| `goatgan_http_requests_in_flight` | gauge | | 처리 중인 HTTP 요청(저장소, 관리 API, 로그인). `/metrics`, 콘솔 WebSocket, 화면 파일은 빼요 |
| `goatgan_repository_info` | gauge | `repo`, `format`, `kind` | 저장소 목록(값 1) |
| `goatgan_repository_files`, `goatgan_repository_bytes` | gauge | `repo` | 저장소 파일 수와 크기 합(group 제외, 같은 내용은 저장소마다 셈) |
| `goatgan_blobs`, `goatgan_blob_bytes` | gauge | `storage` | storage마다 실제 내용 수와 크기(중복 제거 후). 비어 있는 storage는 0 |
| `goatgan_network_mode` | gauge | `mode` | 설정된 네트워크 모드(현재 것이 1) |
| `goatgan_network_offline` | gauge | | proxy가 캐시만 쓰는 중이면 1 |
| `goatgan_network_last_probe_timestamp_seconds` | gauge | | auto 모드의 마지막 연결 확인 |
| `goatgan_upstream_up` | gauge | `repo` | proxy의 마지막 upstream 결과(성공 1, 502 0). 아직 요청하지 않은 proxy는 없음 |
| `goatgan_upstream_errors_total` | counter | `repo` | upstream 실패로 502를 준 요청 |
| `goatgan_upstream_last_success_timestamp_seconds` | gauge | `repo` | 마지막으로 upstream에서 받은 시각 |
| `goatgan_jobs` | gauge | `name`, `state` | 서버가 기억하는 작업(실행 중 + 최근 끝난 100개) |
| `goatgan_jobs_running` | gauge | | 실행 중인 작업 |
| `goatgan_cleanup_last_run_timestamp_seconds` | gauge | `repo` | 마지막 정리가 끝난 시각 |
| `goatgan_cleanup_removed_files_total`, `goatgan_cleanup_removed_bytes_total` | counter | `repo` | 정리로 지운 파일과 바이트 |
| `goatgan_gc_last_run_timestamp_seconds` | gauge | | 마지막 GC(미리보기 포함)가 끝난 시각 |
| `goatgan_gc_reclaimed_bytes_total` | counter | | GC가 회수한 바이트 |
| `goatgan_gc_missing_blobs` | gauge | | 마지막 GC가 찾은 내용 없는 블롭 |
| `goatgan_build_info`, `goatgan_start_time_seconds` | gauge | `version` | 버전, 시작 시각 |

* 요청 지표는 콘솔 요청 계측(`Events::request`)과 같은 곳에서 세요. `/repository/…`와 OCI `/v2/…` 요청이에요. group으로 들어온
  요청은 group 이름으로 세고, upstream 상태는 실제로 답한 proxy 멤버에 매겨요.
* 카운터는 프로세스 시작부터예요. 다시 켜면 0부터 세요(Prometheus `rate()`가 알아서 처리해요). 지운 저장소의 카운터는 다시 켤 때까지 남아요.
* 저장 용량은 `assets`를 저장소별로 모으는 쿼리라 10초 동안 재사용해요.
* 값은 한 번에 모은 `metrics::Snapshot`에서 나와요. `GET /metrics`는 이것을 텍스트로 찍고, OTLP(10.5)는 같은 값을 보내요.

### 10.5 OpenTelemetry (`telemetry.otlp`, `src/telemetry.rs`)

추적과 지표를 OpenTelemetry Collector로 보내요. 기본은 꺼져 있고 `telemetry.otlp`가 있으면 켜져요.

```yaml
telemetry:
  otlp:
    endpoint: http://otel-collector:4318     # /v1/traces, /v1/metrics를 붙여요
    headers: { authorization: { env: OTLP_AUTH } }   # 값을 그대로 적거나 환경 변수에서 읽어요
    traces: true
    metrics: true
    sampleRatio: 0.1                         # 새 추적 중 남기는 비율(기본 1)
    interval: 60s                            # 지표 내보내기 주기
    serviceName: goatgan
```

* OTLP/HTTP(protobuf)만 보내요. gRPC가 필요하면 Collector가 바꿔 줘요. 내보내기는 자기 스레드에서 돌아서 로그와 함께
  런타임보다 먼저 시작해요(`host::init_logging`). 끝날 때 남은 스팬과 지표를 보내고 멈춰요.
* **추적**: `tracing` 스팬이 OTLP 스팬이 돼요. 스팬은 HTTP 요청(`http.rs`의 `track`, 이름은 `GET /repository/{repo}/{*path}`처럼
  라우트 틀), proxy의 upstream 요청(`upstream.fetch`), 작업(`job <이름>`, 시작부터 끝까지)이에요. DB 쿼리는 스팬을 만들지 않아요.
* 들어온 요청의 W3C `traceparent`는 이어받고 표본 결정도 따라요. upstream으로 나가는 요청에는 넣지 않아요(공개 저장소에
  내부 추적 ID를 보내지 않아요).
* **지표**: 10.4의 counter·gauge가 같은 이름과 레이블로 나가요. 10초마다 모은 Snapshot을 observable 계기가 읽어요.
  `goatgan_request_duration_seconds`는 요청이 끝날 때 OTel 히스토그램에 직접 기록해요(버킷은 10.4와 같아요).
* 설정을 바꾸면 다시 시작해야 해요. 헤더의 환경 변수가 없거나 `sampleRatio`가 0~1 밖이면 서버가 뜨지 않아요.
* 시험: `tests/otlp.rs`(가짜 Collector에 스팬과 지표가 도착하는지).

## 11. 세부 동작

여러 장에 걸친 작은 동작과 그렇게 정한 이유를 모았어요.

### 11.1 동시성과 프록시 수신

* 요청은 Tokio 태스크에서 돌고, 저장소마다 `tokio::sync::Mutex`로 쓰기를 맞춰요.
* proxy는 upstream에서 끝까지 받아 저장한 뒤 제공해요. 같은 경로를 동시에 요청하면 저장소·경로별 잠금으로 하나로 합쳐
  upstream에는 한 번만 가고, 기다린 요청은 캐시에서 받아요.

### 11.2 npm

* **버전 unpublish**: npm CLI는 tarball 삭제 URL을 "레지스트리 주소 + tarball URL의 경로 전체"로 만들어서
  `/repository/{repo}/repository/{repo}/{pkg}/-/{file}/-rev/{rev}`처럼 저장소 경로가 두 번 들어와요.
  이 서버는 앞쪽의 `repository/{repo}/`를 걷어내고 지워요. 그래야 문서에서 버전이 빠질 때 tarball도 함께 지워지고 CLI가 오류를 내지 않아요.
* **문서 캐시**: 재작성·병합한 packument를 원본 내용 해시를 키로 메모리 LRU에 캐시해요(64 MiB, 한 문서 16 MiB까지, 3장 npm).
  줄이기 결과도 같은 캐시에 둬요. 실제 `@types/node` packument(11 MB, 버전 2393개)를 release 빌드로 같은 주소에 20번 받은 중앙값은
  proxy 67 ms → 4 ms, proxy 두 개를 병합하는 group 239 ms → 3 ms예요(첫 요청은 그대로 85 ms·215 ms 안팎).
* **줄이기**: tarball이 없는 버전을 packument에서 빼요. hosted는 항상, proxy는 오프라인일 때만 해요(3장 npm, 9.3).
  오프라인 proxy가 upstream의 모든 버전을 보여 주면 클라이언트가 받을 수 없는 버전(404)을 골라요.
* **publish 저장**: 첨부를 임시 파일에 디코딩·해시한 뒤 `RepoAccess::write_file`로 저장해요. 디스크 복사가 한 번 더 들지만
  메모리 사용은 같고, 다른 업로드와 같은 저장 경로를 지나요.
* **시각**: `time` 값을 밀리초 ISO 8601(`2026-01-01T00:00:00.000Z`)로 써요. registry.npmjs.org와 같은 모양이라 클라이언트가 그대로 읽어요.

### 11.3 NuGet

* proxy upstream은 nuget.org의 flat container예요. 서비스 인덱스와 registration은 이 서버가 직접 만들어서 응답 안 주소가
  처음부터 이 서버 주소예요(`X-Forwarded-Proto`/`X-Forwarded-Host`, 없으면 `Host` 기준, 11.7).
* `DELETE`는 버전을 지워요. 서비스 인덱스와 registration에는 `HEAD`도 응답해요.
* push는 512 MiB, 항목 65535개, `.nuspec` 2 MiB까지예요(넘으면 413이나 400). hosted registration은 버전마다 `.nuspec`을
  읽어 설명과 의존성을 채우는데, 2 MiB보다 큰 것(push가 아닌 일반 PUT으로 넣은 것)은 읽지 않고 빈 값으로 둬요.

### 11.4 체크섬과 Content-Type

* 저장된 파일의 `.sha1`·`.md5`·`.sha256`·`.sha512`는 요청 때 계산해요. 올라온 아티팩트 체크섬은 저장된 원래 파일과 맞춰 보고,
  다르면 400, 같으면 저장하지 않아요. 서버가 다시 만드는 `maven-metadata.xml`의 체크섬은 올라와도 저장하지 않아 늘 현재 문서로
  계산해요. 자세한 표는 3장 Maven에 있어요.
* Content-Type은 확장자로 정해요(`service::content_type`).

  | 확장자 | Content-Type |
  |---|---|
  | `pom`, `xml` | `application/xml` |
  | `jar`, `war`, `ear` | `application/java-archive` |
  | `module`, `json` | `application/json` |
  | `sha1`, `md5`, `sha256`, `sha512`, `asc`, `txt` | `text/plain` |
  | `zip` | `application/zip` |
  | `gz`, `tgz` | `application/gzip` |
  | `htm`, `html`, `css`, `js`, `mjs` | `text/html`, `text/css`, `text/javascript` (`; charset=utf-8`) |
  | `png`, `jpg`, `jpeg`, `gif`, `webp`, `avif`, `svg` | 해당 `image/*` |
  | `pdf`, `wasm` | `application/pdf`, `application/wasm` |
  | 그 밖 | `application/octet-stream` |

  OS의 `mime.types`는 읽지 않아요. 같은 파일이 어느 OS에서 돌든 같은 Content-Type을 받아요.

### 11.5 토큰

* 토큰은 `goatgan_` 접두사가 붙고 해시로만 저장해요. 스코프는 `read` / `write` / `admin`이 기본이에요(세분 스코프는 3장 "권한").
* 유효 권한은 소유자 역할과 토큰 스코프의 교집합이에요.
* Basic 인증에 토큰을 비밀번호로 줄 때 사용자 이름은 소유자 이름, 빈 이름(npm `_authToken`), `__token__`(Python 도구) 중 하나여야 해요.

### 11.6 설정의 상대 경로

설정 파일 안의 상대 경로는 설정 파일이 있는 폴더 기준이에요(8.2). 서비스로 실행하면 작업 디렉터리가 정해져 있지 않아서
설정 파일 위치를 기준으로 삼아요. 설정 파일 없이 실행하면 작업 디렉터리 기준이에요.

설정 파일에 모르는 키가 있으면 시작하지 않아요(`unknown field`). 잘못 쓴 키가 조용히 기본값으로 바뀌면, 예를 들어 S3 storage가
빈 로컬 storage로 뜰 수 있어서예요. 저장소 정의(`repositories`)의 항목만 예외예요.

### 11.7 리버스 프록시 신뢰 (`server.trustedProxies`, `src/client_addr.rs`)

클라이언트 주소는 연결 상대의 주소예요. 리버스 프록시 뒤에서는 `X-Forwarded-For`를 읽는데, 믿을 수 있는 상대가 보낸 요청에서만 읽어요.

* `server.trustedProxies`: 믿을 프록시의 주소·CIDR 목록(`10.0.0.0/8`, `fd00::/8`, `192.0.2.7`). 목록에 있는 상대가 보낸 요청만
  헤더를 오른쪽부터 읽고, 목록에 있는 주소(프록시 여러 단)는 건너뛰어요. 처음 만나는 목록 밖 주소가 클라이언트예요.
* 기본값은 빈 목록(아무도 믿지 않음)이에요.

믿을 상대를 목록으로만 정하는 이유예요.

* 어느 상대든 믿으면, 프록시를 거치지 않고 서버에 닿는 누구나 헤더로 주소를 골라 제한을 피할 수 있어요.
  목록 방식은 프록시가 아닌 곳에서 온 헤더를 무시하므로 직접 접속이 열려 있어도 안전해요.
* 프록시가 두 단(L4 로드밸런서 → nginx 등)이면 마지막 항목은 앞단 프록시예요. 목록으로 건너뛸 수 있어요.

이 주소는 로그인·Basic 인증 스로틀링, `console.login` 감사 대상, 로그인 실패·콘솔 연결 로그에 써요. 요청 지표와 콘솔의 요청
이벤트에는 원래 주소가 없어요. `Forwarded`(RFC 7239)는 주요 프록시의 기본값이 아니어서 읽지 않아요. 자세한 규칙은
[control-ui.md](control-ui.md) 3.1절에 있어요.

응답 안 주소를 만드는 `request_base`(`src/http.rs`, npm·NuGet·Cargo)도 `X-Forwarded-Proto`·`X-Forwarded-Host`를 믿을 수 있는
상대가 보낸 요청에서만 따르고, 그 밖에는 `Host`와 `http`를 써요. NuGet 서비스 인덱스와 Cargo `config.json`은 클라이언트가 토큰을
보낼 주소를 담아요. 아무 상대의 헤더나 따르면, 앞에 둔 공유 HTTP 캐시가 꾸민 주소가 든 응답을 저장해 다른 클라이언트의 토큰이
그 주소로 갈 수 있어요. 프록시 뒤에서 클라이언트가 바깥 주소를 받으려면 프록시를 `trustedProxies`에 적어요.

### 11.8 공개 범위와 비활성

저장소마다 익명 읽기(`anonymousRead`), 숨김(`visibility: hidden`), 비활성(`active`)을 둬요(3장 "공개 범위와 비활성").
`GET /api/admin/repos`의 항목에 `active`와 `settings.visibility`가 들어 있어요.

### 11.9 서비스 등록

`goatgan service` 명령으로 systemd와 Windows SCM에 직접 등록해요(8장).

### 11.10 감사 기록

**조회**: REST `GET /api/admin/audit?limit=`는 최신순이고 기본 100·최대 500개예요(더 크면 500으로 줄이고, 1보다 작으면 400). 이전 기록을 넘겨 볼 `before`(항목 `id`)와
거르기 `user`, `action`(접두사, 여러 번), `target`, `since`, `until`을 받아요([control-ui.md](control-ui.md) 7.1).
항목은 `{ id, at, username, action, target }`이고 `at`은 유닉스 초예요. 덧붙일 내용은 `target`에 적어요
(`user.create`는 `사용자: 역할`, `repo.create`는 `저장소: 포맷 종류`).

**기록 이름**: 콘솔 명령과 이름을 맞춰요. 무엇이 바뀌었는지 이름만으로 보이게 동작마다 따로 남겨요.

| 기록 이름 | 언제 남나 |
|---|---|
| `user.create`, `user.delete` | 사용자를 만들거나 지울 때 |
| `user.role` | 사용자 역할을 바꿀 때 |
| `user.password` | 비밀번호를 바꿀 때 |
| `user.password.reset` | 재설정 메일 링크로 비밀번호를 새로 정할 때 |
| `user.profile` | 계정 정보를 바꿀 때 |
| `perm.set`, `perm.revoke` | 저장소 권한을 주거나 거둘 때(콘솔 명령 `perms.*`) |
| `token.create` | 토큰을 만들 때 |
| `token.revoke` | 토큰을 지울 때(콘솔 명령 `tokens.revoke`) |
| `token.revokeAll` | 한 사용자의 토큰을 모두 지울 때 |
| `token.reveal` | 보관한 토큰 값을 다시 볼 때 |
| `repo.create`, `repo.update`, `repo.delete` | 저장소를 만들고, 설정을 바꾸고, 지울 때 |
| `repo.enable`, `repo.disable` | 저장소를 활성화·비활성화할 때 |
| `asset.put` | 파일을 저장할 때. 관리 업로드뿐 아니라 클라이언트의 PUT·publish·push도 남겨요 |
| `asset.delete` | hosted 저장소의 파일을 지울 때 |
| `cache.evict` | proxy 저장소의 파일을 지울 때. proxy에서는 캐시만 비워요 |
| `cache.invalidate` | 캐시를 지우지 않고 만료시켜 다음 요청에 다시 확인하게 할 때(작업 실행기) |
| `cache.negative.clear` | 네거티브 캐시를 비울 때 |
| `import.dir`, `import.archive` | 서버 폴더나 zip·tar.gz를 반입할 때 |
| `bundle.export`, `bundle.import`, `bundle.upload`, `bundle.delete` | 번들을 내보내고, 가져오고, 올리고, 지울 때 |
| `cleanup.run` | 정리 정책을 실행할 때(주기 실행 일정도 여기서 읽어요) |
| `gc.run` | 블롭 GC를 돌릴 때(미리보기는 대상 `dry-run`) |
| `blobs.verify` | 블롭 검증을 돌릴 때 |
| `job.cancel` | 작업을 취소할 때 |
| `network.mode` | 네트워크 모드를 바꿀 때 |
| `rules.reload` | 룰셋을 다시 읽을 때 |
| `server.endpoint` | 듣는 주소나 서버 주소를 바꿀 때(초기 설정 포함) |
| `server.firewall` | 방화벽 규칙을 더하거나 지울 때. 듣는 포트를 바꿔 포트 규칙이 따라갈 때도 남겨요 |
| `console.login`, `console.logout` | 콘솔에 로그인·로그아웃할 때 |

## 12. 범위 밖과 앞으로 할 일

### 12.1 브랜치와 릴리스 워크플로

브랜치는 셋으로 나눠요. `main`은 안정 릴리스, `develop`은 개발, `feature/<기능>`은 기능 하나예요. 기능 브랜치는 `develop`에서
만들어 `develop`으로 병합하고, 릴리스할 때 `develop`을 pull request로 `main`에 병합한 뒤 그 커밋에 `vX.Y.Z` 태그를 붙여요.

워크플로는 `.github/workflows/release.yml` 하나예요. `main`의 릴리스 태그를 push할 때만 돌고, pull request와 브랜치 push에는
돌지 않아요. 태그가 `main`에 없는 커밋이면 거절해요. Linux·Windows·macOS 패키지를 빌드해 릴리스에 올리므로 OS마다 다른
코드(`src/host/`)가 빌드되는지도 여기서 봐요. "Run workflow"에 태그를 주면 그 릴리스를 다시 빌드해요.

* `version` 작업이 `refs/tags/<태그>`를 받아 `main`에 있는지 확인한 커밋 SHA를 내보내고, 뒤의 작업은 모두 그 SHA를 빌드해요.
  `publish`는 올리기 전에 태그가 아직 그 커밋인지 다시 확인해요.
* 기본 `GITHUB_TOKEN` 권한은 `contents: read`예요. 릴리스를 올리는 `publish`만 `contents: write`, 이미지를 올리는 `image`만
  `packages: write`를 받아요.
* 서명 키는 GitHub environment `release`의 secret이에요. 서명하는 `updates`와 `publish`만 그 environment를 쓰고, environment는
  `v*` 태그와 `main`에서만 배포를 받도록 저장소 설정에서 제한해요.
* 외부 action은 커밋 SHA로 고정하고 버전을 주석으로 적어요.

macOS 빌드는 실패해도 릴리스를 막지 않고 macOS 파일만 빠져요. 호스팅 macOS 러너를 오래 받지 못하는 때가 있어서예요.

워크플로에 들어 있지 않아서 손으로 돌리는 것이에요.

* `cargo clippy --workspace --all-targets -- -D warnings`
* `cargo test --workspace`
* `cargo fmt --check`
* DB 서버 시험: PostgreSQL 13, MySQL 8.0, MariaDB 10.6, SQL Server 2019를 띄우고 `GOATGAN_TEST_DATABASES`에 주소를 쉼표로 이어
  `cargo test -p goatgan-server --test databases`(7.2)
* systemd 컨테이너 안 deb·rpm 설치 시험(8.3, 8.5)
* 관리자 권한 Windows에서 `packaging/windows/service-check.ps1`·`msi-check.ps1`
* 설치본별 원격 업데이트와 되돌리기(14.7)
* `claude mcp add`로 실제 바이너리의 `/mcp` 불러 보기(13.1)

### 12.2 일부러 넣지 않은 것

| 영역 | 빠진 것 | 대신 하는 방법, 넣지 않은 이유 |
|---|---|---|
| Docker/OCI | `/v2/_catalog`, 같은 저장소의 다른 이미지 blob 자동 연결 | 콘솔 파일 탭에서 이미지·태그를 봐요. podman·docker의 push·pull에는 필요 없어요(3장 Docker) |
| NuGet | 검색 API, unlist | 패키지 복원에는 flat container와 registration만 써요. 버전을 내리려면 `DELETE`로 지워요(11.3) |
| OS 서비스 | OpenRC, SysV init | `goatgan run`을 그 init 스크립트에서 실행해요(8.3) |
| Content-Type | OS의 `mime.types` 읽기 | 아는 확장자 밖은 `application/octet-stream`이에요(11.4) |

### 12.3 정하지 않은 것

* 콘솔에 관한 제안은 [control-ui.md](control-ui.md) 7장에 있어요.

### 12.4 앞으로 할 일

지금 정해 둔 것은 없어요.

## 13. MCP와 에이전트

에이전트(LLM)가 Goatgan Repo를 조회하고 운영 작업을 돕도록 서버에 MCP(Model Context Protocol) 엔드포인트 `/mcp`가 있어요.
에이전트는 서버 밖에서 headless로 돌아요(13.3). 코드는 `src/mcp.rs`, 시험은 `tests/mcp.rs`예요.

### 13.1 엔드포인트: 같은 포트의 `/mcp`

* 포트를 따로 열지 않아요. `server.listen`(예시 설정은 `:8081`)의 Axum 라우터에 `/mcp`가 붙어 있어요. 방화벽, TLS(`server.tls`나 리버스 프록시),
  `server.baseUrl`은 다른 경로와 같아요.
* 전송은 MCP 표준의 Streamable HTTP예요(공식 Rust SDK `rmcp`). 세션을 두지 않고(stateless) POST마다 JSON으로 답해요.
  서버를 다시 시작해도 클라이언트가 세션을 다시 맺을 필요가 없어요.
* `/mcp`는 콘솔 WebSocket처럼 `http::router`의 `counted` 밖에 있어서 정상 종료(8.2)가 이 연결을 기다리지 않아요.
* 인증은 `Authorization: Bearer <goatgan_ 토큰>`만 받아요. 없으면 401(`WWW-Authenticate: Bearer`)이에요. 기존 `principal`로 풀어서
  권한은 3장 "권한"의 규칙(소유자 역할 ∩ 토큰 스코프)을 그대로 따라요. 콘솔 쿠키 세션과 Basic은 받지 않아요.
* MCP 표준이 요구하는 DNS rebinding 방어로 `Origin` 헤더를 확인해요. 없으면 통과시키고(CLI 클라이언트), 있으면 `server.baseUrl`의
  출처와 같아야 해요. 다르면 403이에요.
* 평문 HTTP로 열면 토큰이 평문으로 오가요. 망 안에서만 쓰고, 에이전트 토큰은 13.4처럼 좁혀요. MCP 표준의 OAuth 인증은 HTTPS가
  필수라서 쓰지 않고 고정 토큰 헤더만 받아요.

클라이언트 예(Claude Code):

```
claude mcp add --transport http goatgan http://repo.example.local:8081/mcp --header "Authorization: Bearer goatgan_..."
```

### 13.2 도구

도구는 `crate::ops`의 동작을 부르고 권한은 REST와 같은 검사로 확인해요. 그래서 감사 기록, 콘솔 이벤트, 오류 코드가 REST·콘솔과 같아요.
오류는 도구 결과의 `isError`에 `{ error, code }`([control-ui.md](control-ui.md) 4.4 오류 코드)를 담아요. 파일 본문은 MCP로
주고받지 않아요(콘솔과 같은 이유예요).

| 도구 | 하는 일 (같은 명령·API) | 목록에 나오는 토큰 | 표시 |
|---|---|---|---|
| `repos.list` | 토큰이 볼 수 있는 저장소 (`GET /api/admin/repos`) | 모두 | 읽기 |
| `repos.get` | 저장소 하나의 설정과 상태 | `system:read`나 어딘가의 `repo:edit` | 읽기 |
| `search` | 검색 (`/api/search`) | 모두 | 읽기 |
| `assets.list` | 폴더 한 단계 (`assets.list`). 비활성 저장소는 `conflict` | 모두(저장소 읽기 권한을 다시 봐요) | 읽기 |
| `jobs.list`, `jobs.get` | 작업 목록·상세 | `system:read` | 읽기 |
| `audit.query` | 감사 기록 거르기 (`audit.query`) | `system:read` | 읽기 |
| `network.status` | 네트워크 모드와 상태 | `system:read` | 읽기 |
| `cleanup.preview` | 정리 미리보기 | `repo:edit`와 `write` | 읽기 |
| `cache.invalidate`, `negativeCache.clear`, `repo.setActive` | 같은 이름의 콘솔 명령 | `repo:edit` | 되돌릴 수 있는 변경 |
| `network.probe`, `rules.reload` | 같은 이름의 콘솔 명령 | `system:edit` | 되돌릴 수 있는 변경 |
| `libraries.importArchive`, `libraries.importBundle`, `libraries.prefetch` | 라이브러리 일괄 추가 (아래) | 아래 | 되돌릴 수 있는 변경 |
| `libraries.delete`, `libraries.cleanup` | 라이브러리 일괄 삭제 (아래) | `repo:edit`와 `write`, `mcp.destructive` | `destructiveHint: true` |

넣지 않은 것: 저장소 만들기·지우기, 사용자·권한·토큰, GC, 서버 경로 반입(`import.dir`, `bundle.import`의 `path`). 되돌릴 수 없거나
권한을 넘겨주는 동작이라 사람이 콘솔이나 REST로 해요.

* 도구 목록은 호출한 토큰이 쓸 수 있는 것만 보여 줘요. 목록은 넓게 거르고, 부를 때 대상 저장소의 권한을 다시 봐요. 권한이 없으면 `forbidden`이에요.
* 작업을 시작하는 도구는 `{ jobId }`를 돌려줘요. `wait: true`면 작업이 끝날 때까지(최대 10분) 기다려 작업 상태를 돌려줘요. `jobs.get`도 `wait`을 받아요.
* MCP로 들어온 변경은 감사 기록에서 토큰 이름으로 가려요. 에이전트 토큰은 이름에 `agent-`를 붙여요(13.4).

**라이브러리 일괄 추가**

파일 본문은 MCP로 보내지 않아서, 추가는 이미 서버에 있는 본문이나 원격을 가리켜요. 모두 작업(`jobs`)으로 돌아요.

| 도구 | 하는 일 | 권한 |
|---|---|---|
| `libraries.importArchive` `{ repo, uploadId, strip?, wait? }` | 에이전트가 REST `POST /api/admin/uploads`로 올린 zip·tar.gz를 hosted 저장소에 반입해요(`import.archive`) | `repo:<이름>:edit`와 `write` |
| `libraries.importBundle` `{ file, repos?, map?, create?, wait? }` | 번들 폴더의 망분리 번들을 가져와요(`bundle.import`). `path`는 받지 않아요 | `system:edit`와 `write`, `create`면 `repo:create`도 |
| `libraries.prefetch` `{ repo, paths[], wait? }` | proxy 저장소가 원격에서 받아 캐시에 채워요. 의존성 목록을 미리 받아 두는 용도예요. 작업과 감사 기록 이름은 `cache.prefetch`이고 결과는 `{ fetched, missing, failed }`예요. 호출당 1000개, `offline`이면 `unavailable`, proxy가 아니면 `bad_request` | `repo:<이름>:edit` |

**라이브러리 일괄 삭제**

* `libraries.delete` `{ repo, paths[] | prefix, confirm? }`는 두 번 불러요. `confirm` 없이 부르면 아무것도 지우지 않고 대상 목록,
  개수, 바이트와 `confirm` 값(대상 경로·sha256 목록의 sha256)을 돌려줘요. 같은 인자에 그 `confirm`을 주어야 지워요. 사이에 대상이
  바뀌었으면 `conflict`예요. 에이전트가 미리 본 것과 다른 파일을 지우지 않게 하려는 거예요.
* 호출당 1000개까지예요. 파일마다 `assets.delete`와 같은 감사 기록(hosted `asset.delete`, proxy `cache.evict`)과 `repos` 이벤트가 남아요.
* `libraries.cleanup` `{ repo, policy?, confirm?, wait? }`도 같은 두 단계로 `cleanup.preview` → `cleanup.run`을 해요. `confirm`은 정리 계획의 지문이에요.
* 권한은 REST의 파일 삭제와 같아요(`repo:<이름>:edit`와 `write`).
* 삭제 도구는 서버 설정 `mcp.destructive: true`일 때만 목록에 나오고 부를 수 있어요(기본 `false`). 끈 서버에서 부르면 `forbidden`이에요.

**Resources**

읽기 전용으로 `goatgan://openapi.json`(`GET /api/openapi.json`과 같음), 내장 룰셋 `goatgan://formats/builtin/<이름>.yaml`,
사용자 룰셋 `goatgan://formats/extra/<파일>`(`formats.extraDir`)을 내줘요.

설정:

```yaml
mcp:
  destructive: false   # true면 libraries.delete, libraries.cleanup을 내줘요
```

### 13.3 에이전트는 서버 밖에서 headless로

| 방식 | 결정 |
|---|---|
| 서버 밖 headless 에이전트(CI·cron에서 `claude -p`나 Agent SDK)가 `/mcp`나 REST를 불러요 | **이렇게 해요.** 서버에는 `/mcp`만 있어요. REST만으로도 돼요(OpenAPI, `?wait=true`) |
| 서버가 LLM API를 직접 불러 콘솔에 도우미를 둬요 | 하지 않아요. 망분리·`offline`(1장 네트워크 모드)이 주 시나리오라 외부 API를 못 쓰는 곳이 많고, API 키를 보관해야 하며, 저장소 이름·감사 기록이 밖으로 나가요 |
| 서버가 `claude` CLI 프로세스를 띄워요 | 하지 않아요. 서비스 계정(systemd, Windows SCM)에 CLI 설치와 로그인이 묶여요 |

쓰임새 예: 야간 점검(`blobs.verify` 결과와 실패한 작업 요약), 번들 반입 뒤 검증 리포트, 정리 정책 미리보기 리포트,
"이 패키지·버전이 있나" 같은 질문에 답하기.

### 13.4 에이전트 토큰

* 에이전트 전용 역할은 없어요. 읽기 전용 운영 에이전트는 `system_manager` 계정에 `read,system:read` 토큰,
  저장소 하나만 보는 에이전트는 `repo:<이름>:read` 토큰이에요. 변경 도구를 쓰려면 그 동작의 스코프(`repo:<이름>:edit` 등)를 더해요.
* 라이브러리 일괄 관리 도구를 쓰는 에이전트는 대상 저장소만 `repo:<이름>:edit`·`write`로 주고, 일괄 삭제를 맡길 서버만 `mcp.destructive`를 켜요.
* `expiresInDays`로 만료를 꼭 걸어요.
* `admin` 스코프 토큰은 에이전트에 주지 않아요.
* 에이전트에 넣는 고정 토큰은 콘솔에서 "값 보관하기"로 만들면 잃어버려도 다시 볼 수 있어요(3장 "토큰 값 보관").

### 13.5 시험

`tests/mcp.rs`가 확인하는 것:

* 토큰이 없으면 401, 다른 `Origin`은 403이에요.
* 도구 목록이 스코프에 따라 달라지고, 권한 없는 호출은 `forbidden`이에요.
* 읽기 도구의 결과, 변경 도구가 REST와 같은 감사 기록을 남기는 것, `libraries.prefetch`가 `offline`에서 `unavailable`인 것.
* 일괄 삭제는 `confirm` 없이 아무것도 지우지 않고, 다른 `confirm`이나 바뀐 대상은 `conflict`예요. `mcp.destructive: false`면
  목록에 없고 불러도 `forbidden`이에요.
* Resources 목록과 읽기.

### 13.6 저장소별 Skill MCP (`/repository/<저장소>/mcp`)

skill 저장소(3.8)는 hosted든 group이든 저장소마다 MCP 서버예요. 코드는 `src/skill_mcp.rs`, 시험은 `tests/skill.rs`예요.

* 전송은 `/mcp`와 같아요(Streamable HTTP, 세션 없음, POST마다 JSON). 열어 두는 연결이 없고, 호출마다 색인과 패키지를 새로 읽어서
  새 버전을 올리면 다음 호출부터 반영돼요. 변경 알림(`list_changed`)은 보내지 않아요.
* 인증과 권한은 저장소 읽기 규칙 그대로예요. 공개·숨김 저장소는 익명으로 읽고, 그 밖에는 `Authorization` 헤더(Bearer `goatgan_` 토큰,
  Basic)가 있어야 해요. 콘솔 세션 쿠키는 받지 않아요. 비활성 저장소는 403, skill 저장소가 아니면 404예요. `Origin` 검사는 13.1과 같아요.
* 감사 기록은 남기지 않아요(파일 받기와 같은 읽기예요).

| 도구 | 하는 일 |
|---|---|
| `skills.list { query?, limit?, offset? }` | 이름·설명에서 찾은 skill: `name`, `description`, `version`(최신), `updatedAt`. 색인(DB)만 읽어요. 기본 100개, 최대 500개 |
| `skills.versions { name }` | 버전 목록, 최신순: `version`, `uploadedAt`, `prerelease` |
| `skills.get { name, version? }` | 지침(`SKILL.md`에서 앞머리를 뺀 본문)과 파일 목록, `version`, 패키지 `sha256`, `package { url, sha256, size }`, `local`, `localCache`(아래). 버전을 주지 않으면 최신이에요 |
| `skills.readFile { name, path, version? }` | 딸린 텍스트 파일 하나(1 MiB까지, UTF-8) |

* **Resources**: `skill://<이름>/SKILL.md`(목록), `skill://<이름>/<경로>`(읽기). 최신 버전이에요.
* **Prompts**: skill마다 하나(이름 = skill 이름). 내용은 그 skill을 쓰라는 안내와 지침이에요.
* group은 멤버(중첩 group 포함)를 순서대로 보고, 같은 이름이면 앞 멤버 것만 내줘요.
* 푼 패키지는 패키지 sha256을 키로 메모리에 32 MiB까지 둬요. 블롭은 내용 주소라 같은 키의 내용이 바뀌지 않아서 비울 필요가 없어요.
* 지침만 있는 skill은 설치하지 않고 이 서버에서 읽어 따라요.

**로컬 캐시**: MCP 서버는 에이전트 PC에 파일을 쓸 수 없고 `skills.readFile`은 텍스트만 줘요. 그래서 문서(`.md`, `.markdown`, `.txt`)
밖의 파일(스크립트, CLI, 데이터)이 있는 skill은 `local: true`이고, `skills.get`이 그 패키지를 PC에 두는 명령을 함께 줘요.

* 캐시 폴더는 패키지 sha256으로 이름 지어요. macOS·Linux는 `$HOME/.cache/goatgan/skills/<이름>/<sha256>/`, Windows는
  `%LOCALAPPDATA%\goatgan\skills\<이름>\<sha256>\`예요. 같은 지문의 내용은 바뀌지 않아서 폴더가 있으면 다시 받지 않고, 새 버전은
  새 폴더로 받아요. 그래서 매 호출에 오가는 것은 지침과 지문뿐이고, 패키지는 그 PC에서 처음 쓸 때와 새 버전이 나왔을 때만 받아요.
* `localCache.posix.command`(sh, `curl`·`unzip`/`tar`), `localCache.windows.command`(PowerShell, `Invoke-WebRequest`·`tar`)는 폴더가 없을 때만
  받아서 sha256을 확인하고, 임시 폴더에 푼 뒤 제자리로 옮겨요. 지문이 다르면 실패하고 폴더를 만들지 않아요. 끝나면 skill 폴더
  (`localCache.*.dir`, 압축 파일 안 최상위 폴더 포함)를 출력해요.
* 익명으로 읽는 저장소가 아니면 `GOATGAN_TOKEN` 환경 변수의 토큰을 `Authorization: Bearer`로 보내요. `.mcp.json`과 같은 변수예요.
* 명령은 에이전트가 자기 쉘로 실행해요. 서버의 `instructions`가 `local: true`일 때 먼저 실행하고 출력된 폴더의 파일을 쓰라고 알려 줘요.
* 명령은 실행할 때마다 지금 쓰는 폴더의 수정 시각을 갱신하고, 같은 skill의 다른 버전 폴더 중 7일 넘게 쓰지 않은 것을 지워요.
  다른 세션이 쓰고 있는 버전이나 `version`으로 고정해 쓰는 버전은 쓸 때마다 갱신되니 남아요. 지우지 못한 폴더(Windows에서 실행
  중인 파일이 있을 때)는 다음 실행 때 다시 시도해요. 더 쓰지 않는 skill의 폴더는 남으니, 필요하면 `~/.cache/goatgan/skills`를
  지워도 다음 호출에 다시 받아요.

**연결 설정**: `GET /repository/<저장소>/mcp.json`이 클라이언트 설정(`.mcp.json`)을 돌려줘요. 주소는 `server.baseUrl`, 없으면 요청한 주소예요.
익명으로 읽는 저장소는 `headers`가 없고, 그 밖에는 `GOATGAN_TOKEN` 환경 변수를 가리켜요. 이 경로는 콘솔 세션으로도 읽어서 콘솔 "클라이언트 설정"
탭과 둘러보기 화면이 이 값을 그대로 보여 줘요.

```json
{ "mcpServers": { "skills": {
    "type": "http",
    "url": "https://repo.example.local/repository/skills/mcp",
    "headers": { "Authorization": "Bearer ${GOATGAN_TOKEN}" } } } }
```

## 14. 자체 업데이트

서버를 새 릴리스로 바꾸는 길이 둘 있어요. GitHub 릴리스(또는 같은 구조의 내부 저장소)에 닿는 서버는 CLI `goatgan update`가 직접 받고,
닿지 못하는 폐쇄망 서버는 관리 콘솔의 업데이트 화면(또는 REST)으로 업데이트 패키지를 올려 원격으로 바꿔요. 두 길 모두 같은 검증·교체·되돌리기 코드를 써요.

### 14.1 제약

* Linux 서비스는 root지만 `ProtectSystem=strict`, `NoNewPrivileges=true`, 좁힌 capability로 돌아요(8.3). `/usr/bin`과
  `/usr/local/bin`은 읽기 전용이고 `dpkg`·`rpm`도 실행할 수 없어요. 그래서 **서버 프로세스는 바이너리를 직접 바꾸지 않아요.**
* Windows 서비스는 `LocalSystem`이라 파일은 바꿀 수 있지만, 자기 서비스를 멈추면 자기도 끝나요. 교체는 서비스 밖의 프로세스가 해요.
* 설치 방식이 넷이에요: tar.gz·zip(+ `service install`), deb·rpm, msi, macOS tar.gz(서비스 없음). 방식마다 교체 방법이 달라요.
* sqlx 마이그레이션은 앞으로만 가요(7.2). 새 버전이 스키마를 바꾸면 이전 바이너리는 그 DB를 열지 못해요. 그래서 교체 전에 DB를 복사해 둬요.
  DB 서버(7.3)는 서버가 복사할 수 없어서 운영자가 백업해요.
* 릴리스의 `SHA256SUMS`는 같은 곳에서 받은 파일이라 그것만으로는 변조를 막지 못해요. 그래서 서명해요.

### 14.2 릴리스 서명과 업데이트 패키지

* release.yml이 `SHA256SUMS`에 Ed25519로 서명해 `SHA256SUMS.sig`(64바이트 서명)를 함께 올려요. 개인키는 GitHub environment `release`의
  secret `RELEASE_SIGNING_KEY`(PEM)에 있고, 공개키는 `crates/goatgan-server/update/release-keys.pem`으로 바이너리에 들어가요. 공개키는 목록이라
  키를 바꿀 때는 새 키를 이전 키로 서명한 릴리스에 먼저 넣어요. 공개키가 하나도 없는 빌드는 업데이트를 거절해요.

  ```
  openssl genpkey -algorithm ed25519 -out release-key.pem        # 개인키: secret RELEASE_SIGNING_KEY
  openssl pkey -in release-key.pem -pubout                       # 공개키: update/release-keys.pem에 더함
  ```

* OS마다 업데이트 패키지(`packaging/update-package.sh`)를 하나 더 올려요. 폐쇄망에는 이 파일 하나만 가져가면 돼요.

  ```
  goatgan-<버전>-linux-x86_64.update      (tar)
  ├─ manifest.json      version, os, arch, minFrom(이 버전부터 바로 올릴 수 있음), migrations(마이그레이션 파일 이름), notes
  ├─ SHA256SUMS         manifest.json과 릴리스 파일들
  ├─ SHA256SUMS.sig
  └─ goatgan-<버전>-linux-x86_64.tar.gz, goatgan_<버전>-1_amd64.deb, goatgan-<버전>-1.x86_64.rpm
                                           (Windows: -windows-x86_64.zip, .msi / macOS: -macos-universal.tar.gz)
  ```

* tar 항목 이름은 경로 구분자(`/`, `\`)와 `:`(Windows 드라이브)가 없고 `.`으로 시작하지 않는 이름 하나여야 해요. 아니면 그 항목을
  쓰기 전에 `bad_package`로 거절해요. 서명 확인보다 먼저 풀어도 풀 폴더 밖에는 쓰지 않아요.
* 검증 순서: 서명(내장 공개키) → 각 파일의 sha256과 목록에 있는 파일이 모두 있는지 → `manifest.json`의 os·arch가 이 서버와 같은지 →
  설치 방식에 맞는 파일이 있는지 → 버전이 지금보다 높은지 → `minFrom` 이상인지. 거절 이유는 `bad_package`, `bad_signature`,
  `bad_checksum`, `wrong_platform`, `wrong_install`, `not_newer`, `too_old_to_upgrade_from`이에요. 크기 상한은 512 MiB예요.
* `/health`는 `ok`를 주고, `/health?verbose`는 `{ status, version }`을 줘요. 교체 뒤 새 버전이 떴는지 이걸로 확인해요.

### 14.3 설치 방식별 교체

설치 방식은 바이너리 위치와 서비스 등록으로 알아내요. 환경 변수 `GOATGAN_INSTALL=container`가 있으면 컨테이너(8.6)예요. Linux에서 패키지 unit(`/usr/lib/systemd/system/goatgan.service`)이 있으면
deb(`/var/lib/dpkg/info/goatgan.list`가 있을 때)나 rpm, Windows에서 `Program Files\Goatgan Repo\bin` 아래면 msi, 그 밖은 압축 파일 설치예요.

| 설치 방식 | 교체 |
|---|---|
| tar.gz·zip | 새 바이너리를 `goatgan.new`로 풀고 `--version`이 패키지 버전인지 먼저 확인해요. 그 뒤 `goatgan` → `goatgan.old`, `goatgan.new` → `goatgan` 순서로 rename해요. Windows도 실행 중인 exe의 이름은 바꿀 수 있어요 |
| deb | `dpkg --force-confdef --force-confold -i <파일>` (설정 파일을 묻지 않아요) |
| rpm | `rpm -U <파일>` |
| msi | `msiexec /i <파일> /qn /l*v <data.dir>\update\msiexec.log`. 실행 중인 `goatgan.exe`는 바로 바뀌지 않아서 CLI는 복사본으로 다시 실행해요(14.4) |
| macOS | 압축 파일 설치와 같아요. 서비스가 없어서 다시 시작은 사람이 해요. 원격 업데이트(14.5)는 쓸 수 없어요 |
| 컨테이너 | 바꾸지 않아요. 업데이트 패키지에 컨테이너용 파일이 없어서 `wrong_install`이에요. 새 이미지로 컨테이너를 다시 만들어요 |

공통 절차(`src/host/update.rs`의 `apply`):

1. 서비스를 멈추고 `<data.dir>/goatgan.lock`(9.4)을 잡아 서버가 끝났는지 확인해요.
2. DB 파일을 `<data.dir>/backups/pre-<새 버전>-<시각>/`에 복사하고 `backup.json`(이전·새 버전, 바이너리 경로)을 남겨요.
   블롭은 내용 주소라 건드리지 않아요. 백업은 최근 3개를 남겨요.
   DB 서버(7.3)는 복사하지 않고 `backup.json`만 남겨요. 패키지의 마이그레이션(`manifest.migrations`의 `postgres/0002_...sql`처럼
   DB 폴더별 이름) 가운데 그 DB에 아직 없는 것이 있으면, 운영자가 DB를 백업했다는 확인(CLI `--db-backed-up`, 콘솔 `dbBackedUp`)이
   있어야 진행하고 없으면 `db_backup_required`로 거절해요.
3. 위 표대로 바꿔요.
4. 서비스를 시작하고(패키지가 이미 시작했으면 그대로) `/health?verbose`가 새 버전을 줄 때까지 기다려요(120초).
5. 실패하면 압축 파일 설치는 `.old` 바이너리와 DB 백업을 되돌리고 다시 시작해요. deb·rpm·msi는 이전 패키지를 설치하고 DB를 백업에서
   복사하라고 결과에 적어요.
   DB 서버에 마이그레이션이 있던 업데이트는 바이너리를 되돌리지 않고, DB를 백업에서 복원하라고(`rollback_needs_db_restore`) 결과에 적어요.
6. 결과를 `<data.dir>/update/result.json`에 써요. 서버는 시작할 때와 실행 중 30초마다 이 파일을 찾아 감사 기록(`update.applied`,
   `update.rolledBack`, `update.failed`)을 남기고 `last-result.json`으로 옮겨요. 도우미는 새 서버가 뜬 뒤에 이 파일을 써요.

`goatgan update rollback`은 압축 파일 설치를 가장 최근 백업과 `.old`로 되돌려요. 패키지 설치는 이전 패키지를 설치하는 것으로 되돌려요.
DB 서버에 마이그레이션을 적용한 업데이트는 되돌리지 않고 `rollback_needs_db_restore`로 거절해요. 이전 바이너리는 새 스키마를 열지
못해서, 운영자가 DB를 백업에서 복원한 뒤 이전 패키지를 설치해요.

### 14.4 CLI

```
goatgan update --check                         새 버전이 있는지만 확인
goatgan update [--version X.Y.Z] [--yes]       GitHub 릴리스(또는 update.source)에서 받아 교체
goatgan update --file <업데이트 패키지>          가져온 .update 파일로 교체 (폐쇄망, 서버가 꺼져 있어도 돼요)
goatgan update rollback                        직전 업데이트 되돌리기 (압축 파일 설치)
```

`--db-backed-up`은 DB 서버(7.3)를 쓰고 패키지가 그 DB에 마이그레이션을 더할 때, 운영자가 DB를 백업했다는 확인이에요(14.3).

* root 또는 관리자 권한으로 실행해요. `service install`처럼 스스로 권한을 올리지 않아요.
* msi 설치본에서는 `<data.dir>\update\cli-<pid>\`에 자기 복사본을 만들어 같은 명령을 다시 실행하고, 그 복사본이 설치된 `goatgan.exe`를
  바꿔요. 실행 중인 파일은 msiexec가 재부팅 뒤로 미루기 때문이에요.
* 최신 버전은 `<update.source>/latest/download/SHA256SUMS`(서명 확인)에 있는 업데이트 패키지 이름에서 읽고, 받는 곳은 그 버전의
  `<update.source>/download/v<버전>/`이에요. `update.source`에 내부 raw 저장소 URL을 주면 같은 경로 구조로 거기서 받아요. 외부망
  goatgan이 raw proxy로 릴리스를 캐시하고 이송 번들(9장)로 넘기면 폐쇄망 서버도 이 길을 써요.
* 다운그레이드는 `--version`에 낮은 버전과 `--allow-downgrade`를 함께 줄 때만 해요.
* `update.check: true`이고 네트워크가 `offline`이 아니면 서버가 하루에 한 번 최신 버전을 확인해 `<data.dir>/update/latest.json`에 적고,
  `update.status`의 `latest`로 알려요. 기본은 꺼짐이에요.

설정:

```yaml
update:
  source: https://github.com/KonnaCoffe/goatgan_repo/releases
  check: false    # 하루 한 번 새 버전 확인
  remote: false   # 관리 콘솔 원격 업데이트(14.5)
```

### 14.5 관리 콘솔 원격 업데이트 (폐쇄망)

폐쇄망 서버는 GitHub 릴리스를 보지 못해요. 관리자가 `.update` 파일을 올리고 적용하면, 서버 밖의 업데이트 도우미가 14.3의 절차를 실행해요.

**켜기**: 관리자가 root로 소프트웨어를 설치하게 되는 기능이라 기본은 꺼짐이에요. 설정 `update.remote: true`와 OS 쪽 도우미가 모두
있어야 적용할 수 있어요. 꺼져 있으면 올리기와 적용은 `unavailable`이에요.

| | Linux | Windows |
|---|---|---|
| 도우미 | `goatgan-update.path`(`PathChanged=<data.dir>/update/request.json`) + `goatgan-update.service`(oneshot, root, 샌드박스 없음, `ExecStart=<바이너리> update apply --staged --config <설정>`) | 서버가 설치된 `goatgan.exe`를 `<data.dir>\update\helper.exe`로 복사해 `update apply --staged`로 띄워요(`DETACHED_PROCESS`, `CREATE_BREAKAWAY_FROM_JOB`). 서비스가 멈춰도 계속 돌아요 |
| 설치 | `service install`과 deb·rpm이 두 unit을 넣되 켜지 않아요. 관리자가 `systemctl enable --now goatgan-update.path` | 따로 없어요. 서비스가 `LocalSystem`이에요 |
| 켜졌는지 확인 | `systemctl is-enabled goatgan-update.path` | `update.remote` 설정만 봐요 |

도우미는 서비스와 다른 unit·프로세스라 `systemctl restart goatgan`이나 msi의 서비스 중지에 같이 끝나지 않아요. 도우미가 실행하는
바이너리는 **이미 설치된 것**이에요. 올라온 패키지 안의 코드는 검증이 끝나기 전에 실행하지 않아요.

**흐름**

1. **올리기**: `PUT /api/admin/update/packages/{file}`(번들 올리기와 같은 모양, 9.4). 비밀번호로 로그인한 `admin`(콘솔 세션이나 Basic)만
   돼요. 토큰은 `forbidden`이에요. `<data.dir>/update/incoming/`에 스트리밍으로 받아요. 이미 적용 중이면 `conflict`예요.
2. **서버 검증**: 14.2의 검증을 하고 `<data.dir>/update/staged/<버전>/`에 풀어요. 올라온 패키지는 하나만 두고, 실패하면 이유와 함께
   지우며 이전에 올린 것은 그대로예요. 응답은 `{ version, notes, newMigrations, file, uploadedAt }`이에요. `newMigrations`는
   `manifest.json`의 `migrations`에서 `_sqlx_migrations`에 없는 것이에요. 감사 기록은 `update.upload`예요.
3. **적용**: `POST /api/admin/update/apply` `{ version, at?, password }`. 자기 비밀번호를 다시 넣어요(틀리면 `forbidden`, 로그인 실패처럼
   스로틀링). `at`(Unix 초)이 미래면 `<data.dir>/update/schedule.json`에 예약하고(감사 `update.schedule`), 서버의 백그라운드 루프가
   그 시각에 시작해요. 시작할 때 실행 중인 작업(`jobs`)이 있으면 `conflict`예요. 서버는 `<data.dir>/update/request.json`(버전, 요청한 사용자,
   시각)을 쓰고 감사 기록 `update.request`를 남긴 뒤 도우미를 깨워요.
4. **도우미**(`goatgan update apply --staged`): `request.json`을 지우고, 올라온 패키지를 root만 쓸 수 있는 폴더(Linux
   `/var/lib/goatgan-update`, Windows `%ProgramData%\Goatgan Repo\update-root`)로 **복사한 다음 다시 검증해요.** 서비스 계정이 쓸 수 있는
   폴더의 파일을 믿지 않아서, 검증과 사용 사이에 바뀌는 일을 막아요. 그 뒤 14.3의 공통 절차를 따르고 `result.json`을 써요.
   같은 이유로 `request.json`의 버전이 semver가 아니면 아무 폴더도 건드리지 않고 실패로 끝내고, 지울 백업은 `backup.json`에 적힌
   경로가 아니라 그 파일이 있는 `backups/` 아래 폴더예요. 이 폴더에 쓰는 파일(`*.json.tmp`, 백업 폴더와 DB 복사본)은 늘 새로 만들어서
   미리 놓인 링크를 따라 쓰지 않아요.
5. **결과**: 새로 뜬 서버가 `result.json`을 감사 기록으로 옮기고, `GET /api/admin/update`의 `last`로 보여 줘요.

**콘솔 화면** (메뉴 "업데이트", `#/update`)

* 지금 버전, 설치 방식, 서비스로 도는지, `update.check`가 찾은 새 릴리스를 보여 줘요.
* "파일 고르기"로 `.update`를 올려요(흐름 1~2). 거절되면 이유(`bad_signature`, `not_newer` 등)를 한국어로 보여 주고, 이미 올라온 패키지는 그대로예요.
* 올라온 패키지의 바뀌는 버전, 설치할 파일, 새 마이그레이션, 릴리스 노트, 실행 중인 작업 수를 보여 줘요. "지금" 또는 "시각 정하기"를
  고르고 내 비밀번호를 넣어 적용하거나 예약해요. 실행 중인 작업이 있으면 "지금" 적용 버튼이 잠겨요. "패키지 지우기"·"예약 취소"는 `update.cancel`이에요.
* 적용하면 화면이 "적용하는 중"으로 바뀌고, 3초마다 `update.status`를 물어봐요. 서버가 다시 시작하는 동안 연결이 끊기면 다시 붙자마자
  상태를 받아 "마지막 업데이트"에 결과를 보여 줘요. 콘솔 화면 파일도 새 버전으로 바뀌었으면 새로 고침 버튼을 보여 줘요.
* `update.remote`가 꺼졌거나 도우미가 없으면 켜는 방법(설정 항목, `systemctl enable --now goatgan-update.path`)을 보여 주고 적용 버튼을 숨겨요.

**보안**

* 도우미는 자기 바이너리에 든 공개키로만 검증해요. 관리자 계정을 빼앗겨도 설치할 수 있는 건 정식 서명된 릴리스뿐이에요.
* 원격 경로는 다운그레이드를 하지 않아요. 알려진 취약 버전으로 되돌리는 공격을 막으려는 것이고, 다운그레이드는 CLI(14.4)로만 해요.
* 한 번에 하나만 돌아요(`conflict`). 올렸지만 적용하지 않은 패키지는 24시간 뒤 지워요.

**콘솔 명령과 REST**

| 명령 | REST | 하는 일 |
|---|---|---|
| `update.status` | `GET /api/admin/update` (`system:read`) | `{ current, remote, helper, installKind, service, staged, scheduled, applying, last, latest }` |
| (올리기) | `PUT /api/admin/update/packages/{file}` | 흐름 1~2. 201 |
| `update.apply` | `POST /api/admin/update/apply` | `{ version, at?, password }`. 흐름 3 |
| `update.cancel` | `DELETE /api/admin/update/apply` | 예약을 취소하고 올라온 패키지를 지워요(감사 `update.cancel`). 이미 적용 중이면 `conflict` |

`update.apply`와 `update.cancel`은 비밀번호로 로그인한 콘솔 연결에서만 돼요. 토큰으로 붙은 연결은 `forbidden`이에요.

### 14.6 코드 위치

* `src/update/`: 서명 확인과 공개키(`mod.rs`), 업데이트 패키지 열기·만들기(`package.rs`), 릴리스 받기(`source.rs`),
  요청·예약·결과 파일(`remote.rs`). OS를 모르는 부분이에요.
* `src/host/update.rs`: 설치 방식 알아내기, 바이너리 교체, `dpkg`·`rpm`·`msiexec` 호출, 서비스 멈추기·시작, DB 백업, 도우미 깨우기.
  OS별 코드는 `#[cfg]`로 `host/` 안에만 둬요.
* `src/ops/update.rs`: 콘솔 명령과 REST(`src/update_api.rs`)가 함께 쓰는 검증, 예약, 감사 기록, 백그라운드 루프.
* `goatgan-update.path`·`.service`는 `systemd.rs`가 만들고, 패키지 파일(`packaging/linux/`)과 같은지는 `tests/packaging.rs`가 확인해요(8.5).
* `packaging/update-package.sh`: release.yml이 업데이트 패키지를 만들 때 써요.

### 14.7 시험

* 단위 시험(`src/update/`): `SHA256SUMS` 읽기, 서명 확인, 버전 비교, 설치 방식별 파일 고르기.
* `tests/update.rs`: 맞는 패키지는 열리고, 다른 키로 서명한 것·다른 OS·서명 뒤 바뀐 파일은 거절해요. 검증 뒤 staged 파일을 바꾸면
  다시 열 때 거절해요. REST는 `update.remote`가 꺼져 있으면 503, 토큰은 403, 낮은 버전과 깨진 파일은 400이고 거절된 업로드가
  이미 올라온 패키지를 지우지 않아요. Unix에서는 압축 파일 설치의 교체와 되돌리기, 버전이 맞지 않는 새 바이너리를 설치하지 않는 것을 확인해요.
  시험은 디버그 빌드에서만 읽는 환경 변수 `GOATGAN_UPDATE_TEST_KEYS`로 시험용 공개키를 더해요.
* 손으로 하는 시험: systemd 컨테이너에서 tar.gz·deb·rpm 설치본을, 관리자 권한 Windows에서 zip·msi 설치본을 원격 업데이트로 올리고 되돌려 봐요.
