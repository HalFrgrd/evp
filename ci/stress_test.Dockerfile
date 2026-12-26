# syntax=docker/dockerfile:1.7
FROM ghcr.io/charmbracelet/vhs:v0.12.0

# Copy the compiled static binaries from the build context
COPY --from=evp-binary /evp /usr/local/bin/evp
COPY --from=evp-binary /evp_helper_tool /usr/local/bin/evp_helper_tool
COPY --from=evp-binary /xtask /usr/local/bin/xtask

WORKDIR /work

# Copy the stress-test tape and examples
COPY xtask/tapes/ /work/tapes/
COPY examples/ /work/examples/

# Run the evp and VHS stress tests and generate comparison + GIF analyses via xtask
RUN set -euo pipefail; \
    mkdir -p /out; \
    evp /work/tapes/stress_test.tape --output /out/evp.gif --output /out/evp.stats; \
    start_ns=$(date +%s%N); \
    vhs /work/tapes/stress_test.tape -o /out/vhs.gif; \
    end_ns=$(date +%s%N); \
    wall_ms=$(( (end_ns - start_ns) / 1000000 )); \
    xtask stress report \
      --evp-gif /out/evp.gif \
      --evp-stats /out/evp.stats \
      --vhs-gif /out/vhs.gif \
      --vhs-wall-ms "${wall_ms}" \
      --vhs-image "ghcr.io/charmbracelet/vhs:v0.12.0" \
      --out-dir /out \
      --fps 50

# Export stage to get all comparison files back
FROM scratch
COPY --from=0 /out/ /
