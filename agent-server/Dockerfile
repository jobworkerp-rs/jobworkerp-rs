# Agent Server alone, for deployments that run it apart from the jobworkerp
# processes (the all-in-one image can instead run it in its own process).
# Requires a pre-built ./target/release/agent-server, like the other images.
# The binary links only glibc, so a plain Ubuntu of the build's release runs it.
FROM ubuntu:24.04

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && apt-get clean -y && rm -rf /var/lib/apt/lists/*

RUN useradd --system --user-group --create-home --home-dir /home/jobworkerp jobworkerp \
    && mkdir -p /home/jobworkerp/data \
    && chown jobworkerp:jobworkerp /home/jobworkerp/data

WORKDIR /home/jobworkerp
COPY --chown=jobworkerp:jobworkerp ./target/release/agent-server .

COPY LICENSE-MIT LICENSE-APACHE THIRD-PARTY-LICENSES.txt /usr/share/doc/jobworkerp-rs/

# A container is reached from outside, so it listens on every address; Agent
# Server then requires the external authentication settings. Mount a volume on
# the data directory to keep the registered tools and subagents.
ENV AGENT_SERVER_ADDR=0.0.0.0:8181 \
    AGENT_SERVER_TOOL_REGISTRY_PATH=/home/jobworkerp/data/tool-registry.json \
    AGENT_SERVER_SUBAGENT_REGISTRY_PATH=/home/jobworkerp/data/subagent-registry.json
USER jobworkerp

EXPOSE 8181

CMD ["./agent-server"]
