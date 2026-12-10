# X11 field typing measurements

The Firefox form received all 40 four-character inputs exactly once. Its sibling field stayed empty. With reference typing, the stdio client received a median of 1,372 bytes for discovery and typing together, and requested zero screenshots. With screenshot evidence it received about 85 KB for the same two calls.

| Input pace | Evidence | Samples | Evidence acquisition, median / p95 | Typing, median / p95 | Total, median / p95 | Reply bytes, median / p95 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Natural | Screenshot | 10 | 27 / 42 ms | 549 / 645 ms | 578 / 674 ms | 85,219 / 85,295 |
| Natural | Field reference | 10 | 58 / 89 ms | 618 / 808 ms | 678 / 858 ms | 1,372 / 1,372 |
| Slow | Screenshot | 10 | 30 / 47 ms | 1,136 / 1,315 ms | 1,178 / 1,358 ms | 85,251 / 85,343 |
| Slow | Field reference | 10 | 68 / 215 ms | 1,216 / 1,356 ms | 1,279 / 1,425 ms | 1,372 / 1,372 |

A warmed exact-name lookup of the contact field through `describe_screen` took 47 ms median and 78 ms p95 over 20 calls. Field references reduced the amount of data delivered to the client by about 98%. On this machine, reacquiring the field and checking focus during entry added about 100 ms to median end-to-end time for four characters at either pace.

## Conditions

The test ran on a Ryzen AI 5 340 laptop with Linux Mint 22.3 and Firefox 160.0.1, under Xvfb at 1024 × 768 with a private D-Bus session and a debug desktop build. The browser shared a synthetic form with two fields. Ollama was off. The two paths alternated order on successive samples. Each sample acquired fresh evidence and appended `a@b.` to the same focused field. The form independently reported both field values after input.

Times cover the public MCP stdio round trips, including panel and native-provider work and the selected keyboard pace. The client parsed the replies locally. The timed interval includes zero agent deliberation and zero waiting for handoff. No external vision model interpreted the baseline screenshots. Response sizes count both serialized MCP tool results and exclude JSON-RPC envelopes. Each p95 uses the nearest rank, which is the maximum for a group of ten. Concurrent development activity and randomized human input pacing contribute to variation.

## Reproduce

Install the native Linux test dependencies from the Linux workflow and Firefox. From the repository root, build the adapter and run the measurement under an isolated display.

```sh
cargo build --locked --features desktop
export DESKTOP_MCP_TEST_BIN="${CARGO_TARGET_DIR:-$PWD/target}/debug/linux-desktop-mcp"
export XDG_RUNTIME_DIR="$(mktemp -d)"
export GSETTINGS_BACKEND=memory GSK_RENDERER=cairo
dbus-run-session -- xvfb-run -a -s '-screen 0 1024x768x24 -nolisten tcp' \
  sh -c 'export DESKTOP_MCP_XVFB_DISPLAY="$DISPLAY"
    exec cargo test --locked --features desktop --bin linux-desktop-mcp \
      compare_field_and_frame_typing_over_stdio -- --ignored --nocapture'
```

The test prints a `TIMING` JSON record for each completed measurement.
