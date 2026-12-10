# Linux Desktop MCP developer preview launch kit

Candidate `0.1.0-alpha.1`. Prepare a small, source-first preview for developers using Ubuntu 24.04 LTS on amd64 in an Xorg session. Ask people to try one supervised task on a scratch display. Use the same repository quick start everywhere. Before sharing a public post, verify repository access, a private security reporting route and the candidate's live acceptance results. Add a package download after the exact tagged build passes its install checks and dependency notices are reviewed. [Acceptance checklist](acceptance.md) · [Security reporting](../SECURITY.md)

## GitHub release notes

**Linux Desktop MCP 0.1.0-alpha.1 · Developer preview**

Linux Desktop MCP gives a local Claude Code or Codex session a view of one Linux display. Choose the display in the GTK panel and start in view-only mode. You can also grant keyboard and pointer control for a session and try a click and a line of text in the built-in test window.

This preview targets Ubuntu 24.04 LTS on amd64 in an Xorg session. Start from source and try the screenshot quick start with local descriptions off. X11 window inspection can use your application's accessibility provider, so a client can discover some named controls without requesting an image. Optional local descriptions use a separate Ollama runtime and model download.

A trusted MCP client running under your graphical login can receive screenshots, screen descriptions and visible accessibility information. Use a scratch display. The client may retain or forward what it receives. Physical input pauses assistant input during a control session, and **Stop sharing** ends the grant.

Wayland and macOS are separate development paths. Windows and hosted MCP are outside the scope of this preview.

[Quick start](https://github.com/dhayes/linux-desktop-mcp/blob/v0.1.0-alpha.1/README.md#quick-start) · [Security and privacy](https://github.com/dhayes/linux-desktop-mcp/blob/v0.1.0-alpha.1/docs/security-privacy.md) · [Report preview feedback](https://github.com/dhayes/linux-desktop-mcp/issues/new/choose)

## Initial announcement

I’m opening a small developer preview of Linux Desktop MCP. It gives a local Claude Code or Codex session a screenshot of one display that you choose in a GTK panel. It starts view-only. If you want to try input, grant it for a session and use the built-in counter and text field.

I’m looking for first-run feedback from people using Ubuntu 24.04 on amd64 with Xorg. The most useful report is where you got stuck between building from source, starting the panel and getting the first screenshot. The test runs with local descriptions off. [Project and quick start](https://github.com/dhayes/linux-desktop-mcp)

## Short social post

Linux Desktop MCP developer preview for Ubuntu 24.04 amd64 on Xorg. Share one display with Claude Code or Codex, then try a click in the scratch window with optional input enabled. Build from source and share your first-run feedback. [Quick start](https://github.com/dhayes/linux-desktop-mcp#quick-start)

## Technical introduction

Linux Desktop MCP separates the screen-sharing grant from the client process. The Linux GTK panel chooses the display and owns the grant. The client launches the Rust MCP adapter over stdio, and the adapter reaches the panel through a Unix socket in the user’s private runtime directory. The panel serves screenshots from the chosen display and can return scoped AT-SPI controls on X11 when it can associate those controls with the visible shared window.

A control grant adds pointer and keyboard tools. Those tools check current grant and target evidence before sending input. Physical activity interrupts assistant input and a new observation is needed after handback. Local vision is optional. The panel manages its own Ollama process when descriptions are enabled. The client can still send the returned data to its own model provider. Start with the model-free screenshot quick start on Ubuntu 24.04 amd64 with Xorg. [Tool reference](tool-reference.md) · [Security and privacy](security-privacy.md)

## Community submission draft

### Title

Linux Desktop MCP developer preview for Ubuntu 24.04 Xorg

### Post

I’ve been working on a local MCP server that lets a client see one display selected in a GTK panel. It can take a screenshot, use X11 accessibility to read supported controls, and click or type if you grant input for that session. The panel has a built-in test window to try it on.

The preview target is Ubuntu 24.04 amd64 with Xorg. Build from source and try the view-only quick start with Claude Code or Codex. If you try it, I’d like to know whether you got a screenshot on the first run and whether you could tell when the client could see the screen or send input. Please report your session type and client version. Use the project’s issue forms for concrete setup or behavior reports. [Repository](https://github.com/dhayes/linux-desktop-mcp)

## Show HN preparation

Use this outline after someone outside the project can run the published source quick start. The person who worked on the app should write the submission in their own words and be available to answer questions. Hacker News asks for human-written posts and a project readers can try. Link the runnable repository. [Show HN guidelines](https://news.ycombinator.com/showhn.html) · [Hacker News guidelines](https://news.ycombinator.com/newsguidelines.html)

- Title concept with a `Show HN` prefix and the product’s single-display Linux MCP purpose.
- One personal reason for building it, drawn from the maintainer’s own experience.
- The GTK grant boundary, local stdio transport, and view-only first run.
- How to run the fixture without a live desktop or model, then how to try the Ubuntu Xorg preview with a scratch window.
- A focused question about permission clarity or the first real screenshot.

## Repository, directory and landing copy

| Placement | Copy |
| --- | --- |
| GitHub About | Share one Linux display with a local MCP client. Use a GTK panel for view-only access and optional supervised input. |
| GitHub topics | `mcp`, `linux`, `x11`, `gtk4`, `desktop-automation`, `accessibility`, `rust` |
| Directory short description | Local stdio MCP server for screenshots, X11 accessibility and optional supervised input on a display you select. |
| Directory details | **Linux Desktop MCP** · MIT · Developer preview · Ubuntu 24.04 LTS amd64 on Xorg · Claude Code and Codex local registration · Build from source · Screenshots and supported X11 inspection run with local descriptions off. |
| Landing headline | Share one Linux display with your MCP client. |
| Landing subheading | Choose a display in the GTK panel and start view-only. Enable keyboard and pointer control for a supervised session when you need it. Ubuntu 24.04 amd64 on Xorg developer preview. |
| Landing primary action | [Build and try the preview](../README.md#install-on-ubuntu) |
| Landing secondary action | [Read the sharing and privacy limits](security-privacy.md) |

Use the GitHub repository URL for directory listings that accept source projects. Wait for a compatible package and verified namespace before submitting to an install-oriented registry. The official MCP Registry supports package-based listings with ownership verification and remote-server listings that need a public endpoint. [MCP Registry publishing guide](https://github.com/modelcontextprotocol/registry/blob/main/docs/modelcontextprotocol-io/quickstart.mdx)

## Feedback and next direction

1. Invite a small number of Ubuntu 24.04 amd64 Xorg developers to use the source quick start independently. Capture install outcome, time or step to first screenshot, whether the view-only and control states were clear, and whether stopping sharing was clear. Collect ordinary reports through the issue forms and sensitive reports through the security policy.
2. Fix repeatable first-run and grant-state problems before a wider public post. Keep an issue for installation and client discovery separately from live capture or input failures so the relevant version and evidence stay attached to the problem.
3. After the first path is reliable, qualify physical Ubuntu Xorg hardware and client permission flows, then expand to a defined Wayland compositor and one keyboard and display configuration at a time. Use that evidence to decide whether wider platform packaging or a directory submission is ready.

[Acceptance checklist](acceptance.md) · [Security reporting](../SECURITY.md) · [Demo capture instructions](capture-demo.md)
