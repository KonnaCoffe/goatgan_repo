# goatgan %preun ($1: 0 = removal, 1 = upgrade)
if [ "$1" -eq 0 ]; then
    systemctl disable --now goatgan.service >/dev/null 2>&1 || :
fi
exit 0
