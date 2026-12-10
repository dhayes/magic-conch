# Contributing

Use the [development guide](docs/development.md) to build and test Linux Desktop MCP. For the supervised developer preview, run the [acceptance checks](docs/acceptance.md) with a scratch display, synthetic content and a single trusted MCP client.

## Reporting an issue

Use the [GitHub issue forms](https://github.com/dhayes/linux-desktop-mcp/issues/new/choose) for ordinary bugs and preview feedback. Include the exact build version, OS, architecture, graphical session type, desktop environment and MCP client version. Add the sharing mode, the steps you took and the behavior you expected. A command-line reproduction or a minimal sample helps when it uses only synthetic content.

Review every attachment and log for screen text, filesystem paths, session IDs, account details and secrets before posting. For a suspected vulnerability or inappropriate data exposure, follow the [security reporting policy](SECURITY.md).

## Before opening a pull request

1. Run `cargo fmt --all -- --check` and `cargo test --locked`.
2. For Linux panel or platform work, run `cargo test --locked --features desktop`. See the [Linux workflow](.github/workflows/linux.yml) for the isolated X11, private portal and packaging commands.
3. For native macOS work, run `cargo test --locked --features macos` and `bash scripts/test-macos.sh` on a Mac. [macOS development checks](docs/macos.md#development-checks)
4. Describe what changed, how you verified it, and which platform or permission checks still need a live desktop. Use the [acceptance checklist](docs/acceptance.md) for changes to grants, input, packaging or the first-run workflow.
