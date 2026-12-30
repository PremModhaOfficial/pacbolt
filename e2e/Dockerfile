FROM archlinux:base-devel

RUN pacman -Syu --noconfirm --needed git python time reflector && \
    pacman -Scc --noconfirm

# Create non-root user `tester` with password `testpass`.
# Grant NOPASSWD ONLY to /usr/bin/pacman and /pacbolt-bin (NOT ALL/true),
# so `sudo pacman` runs non-interactively while `sudo -n true` accurately detects
# whether a binary invalidated warm sudo credentials (`sudo -k`) before untrusted AUR builds!
RUN useradd -m -s /bin/bash tester && \
    echo 'tester:testpass' | chpasswd && \
    printf 'tester ALL=(root) ALL\ntester ALL=(root) NOPASSWD: /usr/bin/pacman, /pacbolt-bin\n' > /etc/sudoers.d/tester && \
    chmod 0440 /etc/sudoers.d/tester

COPY setup_fixture.sh /opt/pacbolt-e2e/setup_fixture.sh
RUN chmod +x /opt/pacbolt-e2e/setup_fixture.sh && /opt/pacbolt-e2e/setup_fixture.sh

COPY mock_servers.py /opt/pacbolt-e2e/mock_servers.py
COPY suite.sh /opt/pacbolt-e2e/suite.sh
RUN chmod +x /opt/pacbolt-e2e/mock_servers.py /opt/pacbolt-e2e/suite.sh

USER tester
WORKDIR /home/tester
ENTRYPOINT ["/opt/pacbolt-e2e/suite.sh"]
