# goatgan %post ($1: 1 = install, 2 = upgrade)
install -d -o goatgan -g goatgan -m 0750 /var/lib/goatgan 2>/dev/null || :
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || :
    if [ "$1" -eq 1 ]; then
        systemctl enable --now goatgan.service >/dev/null 2>&1 || :
        echo "goatgan: listening on :8081; open http://localhost:8081/console/ and create the administrator with the code in /var/lib/goatgan/setup.code"
        echo "goatgan: settings: /etc/goatgan/goatgan.yaml, logs: journalctl -u goatgan"
    fi
elif [ "$1" -eq 1 ]; then
    # No running systemd (image build, chroot): enable for the next boot only.
    systemctl enable goatgan.service >/dev/null 2>&1 || :
fi
exit 0
