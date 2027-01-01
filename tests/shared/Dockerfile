FROM ubuntu:24.04
RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends python3 tmux \
    && rm -rf /var/lib/apt/lists/* \
    && for user in alice bob carol; do \
        useradd --no-create-home --home-dir "/tmp/$user" --user-group --shell /bin/bash "$user" || exit 1; \
    done \
    && touch /etc/gflow-test-container
WORKDIR /tmp
ENTRYPOINT ["timeout", "--kill-after=5s", "180s", "python3", "-I", "-B", "-u", "/kit/queue.py"]
