; // Goatgan Repo event log messages (source "Goatgan", Application log).
; // Every message is its insertion string as written, so Event Viewer shows
; // the text the service reported. IDs must match host/eventlog.rs.
; //
; // Regenerate eventlog.rc and MSG00001.bin after editing (Windows SDK):
; //     mc.exe -r . -h . eventlog.mc   (then delete eventlog.h)

MessageIdTypedef=DWORD

LanguageNames=(English=0x409:MSG00001)

MessageId=1
SymbolicName=MSG_STARTED
Language=English
%1%0
.

MessageId=2
SymbolicName=MSG_STOPPED
Language=English
%1%0
.

MessageId=3
SymbolicName=MSG_FAILED
Language=English
%1%0
.
