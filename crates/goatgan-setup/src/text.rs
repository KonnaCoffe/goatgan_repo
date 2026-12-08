//! Screen text in Korean and English.

macro_rules! texts {
    ($($name:ident: $ko:literal, $en:literal;)*) => {
        pub struct Text {
            $(pub $name: &'static str,)*
            pub modes: [&'static str; 3],
        }
        pub const KO: Text = Text { $($name: $ko,)* modes: ["자동", "온라인", "오프라인"] };
        pub const EN: Text = Text { $($name: $en,)* modes: ["Auto", "Online", "Offline"] };
    };
}

texts! {
    title: "Goatgan Repo 설치", "Goatgan Repo Setup";
    welcome: "Goatgan Repo를 설치해요", "Install Goatgan Repo";
    server: "서버 설정", "Server settings";
    port: "포트", "Port";
    port_range: "1에서 65535 사이 숫자를 입력해 주세요.", "Enter a number from 1 to 65535.";
    port_used: "다른 프로그램이 쓰는 포트예요.", "Another program is using this port.";
    url: "외부 URL (선택)", "External URL (optional)";
    url_bad: "http:// 또는 https://로 시작해야 해요.", "Start with http:// or https://.";
    mode: "네트워크 모드", "Network mode";
    storage: "저장소와 업데이트", "Storage and updates";
    data: "데이터 폴더", "Data folder";
    data_bad: "D:\\goatgan처럼 로컬 드라이브의 전체 경로를 입력해 주세요.", "Enter a full path on a local drive, such as D:\\goatgan.";
    data_taken: "다른 파일이 있는 폴더예요. 빈 폴더를 골라 주세요.", "This folder holds other files. Choose an empty one.";
    data_moved: "기존 데이터는 옮겨지지 않아요.", "Existing data does not move.";
    browse: "찾아보기", "Browse";
    firewall: "다른 컴퓨터의 접속 허용 (방화벽)", "Allow other computers to connect (firewall)";
    check: "하루에 한 번 새 버전 확인", "Check for new releases once a day";
    remote: "웹 콘솔에서 원격 업데이트 허용", "Allow remote update from the web console";
    review: "설치 확인", "Review";
    program: "프로그램", "Program";
    config: "설정 파일", "Configuration";
    firewall_rule: "방화벽 규칙", "Firewall rule";
    add: "추가", "Add";
    no_add: "추가 안 함", "Do not add";
    installing: "설치하고 있어요", "Installing";
    done: "설치를 마쳤어요", "Goatgan Repo is installed";
    done_next: "웹 콘솔에서 관리자 계정을 만들어 주세요.", "Create the administrator in the web console.";
    failed: "작업을 마치지 못했어요", "Setup failed";
    not_started: "설치했지만 서비스가 시작하지 않았어요. 이벤트 뷰어의 Windows 로그 > 응용 프로그램에서 Goatgan 오류를 확인해 주세요.", "Installed, but the service did not start. See the Goatgan errors in Event Viewer under Windows Logs > Application.";
    existing: "이전 설정이 남아 있어요", "A previous configuration is here";
    again: "이미 설치되어 있어요", "Goatgan Repo is already installed";
    keep: "설정을 유지하고 다시 설치", "Reinstall and keep settings";
    keep_update: "설정을 유지하고 업데이트", "Update and keep settings";
    keep_install: "기존 설정으로 설치", "Install with this configuration";
    clean: "클린 설치: 설정과 데이터를 지우고 설치", "Clean install: delete settings and data first";
    remove: "제거", "Remove";
    delete_data: "설정과 데이터도 삭제", "Also delete settings and data";
    confirm: "위 폴더가 지워지고 되돌릴 수 없는 것을 확인했어요", "I understand these folders are deleted for good";
    deletes: "지우는 폴더", "Folders to delete";
    removing: "제거하고 있어요", "Removing";
    deleting: "설정과 데이터를 지우고 있어요", "Deleting settings and data";
    starting: "서비스를 시작하고 있어요", "Starting the service";
    removed: "제거했어요", "Goatgan Repo is removed";
    removed_kept: "설정과 데이터는 남아 있어요.", "Settings and data are kept.";
    removed_deleted: "설정과 데이터도 지웠어요.", "Settings and data are deleted.";
    redo: "설정을 다시 하고 설치", "Change settings and reinstall";
    redo_note: "기존 파일은 goatgan.yaml.bak으로 남겨요.", "The old file is kept as goatgan.yaml.bak.";
    newer: "더 새 버전이 설치되어 있어요", "A newer version is installed";
    unreadable: "설정 파일을 읽을 수 없어 설정은 바꿀 수 없어요.", "The configuration cannot be read, so it cannot be changed here.";
    back: "이전", "Back";
    next: "다음", "Next";
    cancel: "취소", "Cancel";
    install: "설치", "Install";
    update: "업데이트", "Update";
    reinstall: "다시 설치", "Reinstall";
    open: "웹 콘솔 열기", "Open web console";
    close: "닫기", "Close";
}
