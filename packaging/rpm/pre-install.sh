# goatgan %pre: the account must exist before rpm sets the config's group.
getent group goatgan >/dev/null || groupadd --system goatgan
getent passwd goatgan >/dev/null || \
    useradd --system --gid goatgan --home-dir /var/lib/goatgan --no-create-home \
        --shell /sbin/nologin --comment "Goatgan Repo" goatgan
exit 0
