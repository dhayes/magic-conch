# Contributing

Use the [development guide](docs/development.md) to build and test Linux Desktop MCP. For the supervised developer preview, run the [acceptance checks](docs/acceptance.md) with a scratch display, synthetic content and a single trusted MCP client.

## Reporting an issue

Use the [GitHub issue forms](https://github.com/dhayes/magic-conch/issues/new/choose) for ordinary bugs and preview feedback. Include the exact build version, OS, architecture, graphical session type, desktop environment and MCP client version. Add the sharing mode, the steps you took and the behavior you expected. A command-line reproduction or a minimal sample helps when it uses only synthetic content.

Review every attachment and log for screen text, filesystem paths, session IDs, account details and secrets before posting. For a suspected vulnerability or inappropriate data exposure, follow the [security reporting policy](SECURITY.md).

## Before opening a pull request

Fork the repository, create a branch, and open a pull request against `main`. Use a draft if you want feedback on work in progress. Describe any changes to sharing permissions, stored data, supported platforms or distribution.

1. Run `cargo fmt --all -- --check` and `cargo test --locked`.
2. For Linux panel or platform work, run `cargo test --locked --features desktop`. See the [Linux workflow](.github/workflows/linux.yml) for the isolated X11, private portal and packaging commands.
3. For native macOS work, run `cargo test --locked --features macos` and `bash scripts/test-macos.sh` on a Mac. [macOS development checks](docs/macos.md#development-checks)
4. Describe what changed, how you verified it, and which platform or permission checks still need a live desktop. Use the [acceptance checklist](docs/acceptance.md) for changes to grants, input, packaging or the first-run workflow.

## Rights and review

Submit code and documentation you have permission to share under the [MIT licence](LICENSE). For third-party code, images or data, identify the source, licence and any required attribution. The [fixture credits](fixtures/README.md) show how existing assets are documented. If you use an AI coding tool, review its output and check the origin of any recognizable external material. Use synthetic data for screenshots and test cases.

Maintainers use the [roadmap](ROADMAP.md) and your verification results to assess a change. For changes to desktop permissions, workflows or packages, explain who can grant access, run code or produce a distributable artifact after the change.
