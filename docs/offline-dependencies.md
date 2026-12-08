# 의존성을 한 번에 모아 망분리 환경으로 옮기기

프로젝트의 의존성 정의(`pom.xml`, `build.gradle`, `package.json`)를 그대로 써서, 인터넷이 닿는 Goatgan의
proxy 저장소를 채우고, 번들 파일 하나로 내보내 망분리 환경의 Goatgan에 넣는다.

```
[인터넷망]  빌드 도구 → Goatgan(proxy) → 원격 저장소
                         │ bundle export
                         ▼  파일 반출
[망분리망]  빌드 도구 → Goatgan ← bundle import
```

아래 예의 주소는 `http://goatgan.example:8081`이고, 저장소는 `configs/goatgan.example.yaml`의 것이다
(`maven-public`, `npm-public`, `maven-central`, `npmjs`). `maven-public`과 `npm-public`은 익명 읽기를 허용한다.

## 1. 인터넷망에서 의존성 받기

proxy는 요청받은 파일만 저장한다. 빌드 도구의 로컬 캐시에 이미 있는 파일은 요청하지 않으므로, **빈 캐시로**
실행한다.

### Node.js

```bash
npm install --registry=http://goatgan.example:8081/repository/npm-public/ --cache ./npm-cache
```

잠금 파일이 있으면 `npm ci`를 쓴다. pnpm은 `pnpm install --registry=... --store-dir ./pnpm-store`를 쓴다.
잠금 파일에 다른 저장소의 tarball 주소가 적혀 있으면 그 주소에서 받으므로, 주소를 Goatgan으로 바꾸거나
잠금 파일을 새로 만든다.

### Gradle

`build.gradle`을 고치지 않고 모든 Maven 저장소를 Goatgan으로 돌리는 init 스크립트 `goatgan.init.gradle`:

```groovy
def url = System.getenv('GOATGAN_MAVEN_URL')
allprojects {
    repositories.all { r ->
        if (r instanceof MavenArtifactRepository) {
            r.url = url
            r.allowInsecureProtocol = url.startsWith('http://')
        }
    }
}
```

```bash
GOATGAN_MAVEN_URL=http://goatgan.example:8081/repository/maven-public/ \
  ./gradlew build -I goatgan.init.gradle --refresh-dependencies
```

* `build`가 쓰지 않는 의존성(다른 태스크 전용)은 그 태스크도 실행해야 받아진다.
* `plugins { }`로 받는 Gradle 플러그인은 `settings.gradle`의 `pluginManagement.repositories`에 같은 주소를 넣고,
  Gradle Plugin Portal(`https://plugins.gradle.org/m2/`)을 원격으로 하는 proxy를 `maven-public`에 더한다.
* Maven Central이 아닌 저장소의 라이브러리는 그 저장소를 원격으로 하는 proxy를 만들어 `maven-public`의 멤버로 둔다.

### Maven

`goatgan-settings.xml`:

```xml
<settings>
  <mirrors>
    <mirror>
      <id>goatgan</id>
      <mirrorOf>*</mirrorOf>
      <url>http://goatgan.example:8081/repository/maven-public/</url>
    </mirror>
  </mirrors>
</settings>
```

```bash
mvn -s goatgan-settings.xml -Dmaven.repo.local=./m2-empty verify
```

Maven 3.8.1부터 HTTP mirror를 막으므로 HTTPS 주소를 쓰거나 설정에서 예외를 둔다. 플러그인까지 받아지도록
`dependency:go-offline`보다 실제로 실행할 목표(`verify`, `package`)를 돌린다.

## 2. 번들로 내보내기

콘솔의 **망분리 번들 → 내보내기**에서 proxy 저장소(`maven-central`, `npmjs`)를 고른다. 명령줄로는 서버를 멈춘 뒤
실행한다.

```bash
goatgan bundle export --config goatgan.yaml --repo maven-central --repo npmjs --name deps --out ./out
```

* 지난번 반출 뒤에 받은 것만: `--since 7d` 또는 `--since 2026-11-01`
* 매체 크기에 맞춰 나누기: `--split-size 4000M`

## 3. 망분리망에서 가져오기

콘솔의 **망분리 번들 → 가져오기**를 쓰거나, 서버를 멈춘 뒤 실행한다.

```bash
goatgan bundle import --config goatgan.yaml ./out/deps.tar --create
```

같은 이름의 저장소가 있으면 그 저장소에 넣고, 없으면 `--create`가 hosted 저장소를 만든다. 이름을 바꿔 넣으려면
`--map maven-central=maven-offline`을 쓴다. 새로 만든 저장소는 group의 멤버에 넣어야 group 주소로 보인다.

콘솔에서 올린 번들 파일은 다 가져오면 서버에서 지우고 작업 결과와 감사 기록만 남긴다.

서버 설정의 `network.mode`를 `offline`으로 두면 원격을 부르지 않고 저장된 파일로만 응답한다. 빌드는 1절과 같은
설정으로 주소만 망분리망의 Goatgan을 가리키면 된다.

## 함께 챙길 것

번들에 담기지 않으므로 따로 반입한다.

* 빌드 도구와 런타임: JDK, Node.js, pnpm
* Gradle 배포판: wrapper가 `services.gradle.org`에서 받는다. zip을 raw 저장소에 올리고
  `gradle/wrapper/gradle-wrapper.properties`의 `distributionUrl`을 그 주소로 바꾼다.
* 설치 스크립트가 인터넷에서 내려받는 npm 패키지의 실행 파일
* 직접 만든 라이브러리: 콘솔의 **파일 등록**에 jar나 npm 패키지를 놓으면 hosted 저장소에 들어간다.
