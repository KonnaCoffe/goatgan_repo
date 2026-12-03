# goatgan %postun ($1: 0 = removal, 1 = upgrade). Data in /var/lib/goatgan is kept.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || :
    if [ "$1" -ge 1 ]; then
        systemctl try-restart goatgan.service >/dev/null 2>&1 || :
    fi
fi
exit 0
