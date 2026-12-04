# goatgan %post ($1: 1 = install, 2 = upgrade)
install -d -m 0750 /var/lib/goatgan 2>/dev/null || :
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || :
    if [ "$1" -eq 1 ]; then
        systemctl enable --now goatgan.service >/dev/null 2>&1 || :
        echo "goatgan: listening on :8081; on this machine open http://localhost:8081/console/ or run 'sudo goatgan setup' to create the administrator"
        echo "goatgan: settings: /etc/goatgan/goatgan.yaml, logs: journalctl -u goatgan; allow other machines in the console (Settings > Firewall)"
    elif systemctl is-enabled --quiet goatgan.service; then
        # Upgrade: the updater stops the service first, and the old package's
        # %postun only restarts a running one.
        systemctl start goatgan.service >/dev/null 2>&1 || :
    fi
elif [ "$1" -eq 1 ]; then
    # No running systemd (image build, chroot): enable for the next boot only.
    systemctl enable goatgan.service >/dev/null 2>&1 || :
fi
exit 0
