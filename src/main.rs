#[cfg(all(target_os = "linux", feature = "desktop"))]
mod desktop;
mod fixture;
#[cfg(any(test, all(target_os = "linux", feature = "desktop")))]
mod handoff;
#[cfg(all(target_os = "linux", feature = "desktop"))]
mod input;
mod keyboard_input;
#[cfg(feature = "macos")]
mod macos;
mod natural;
mod observation;
mod ollama;
#[cfg(all(target_os = "linux", feature = "desktop"))]
mod ollama_supervisor;
mod stdio_lifetime;
mod tools;
mod verification;
#[cfg(all(target_os = "linux", feature = "wayland"))]
mod wayland;
#[cfg(all(target_os = "linux", feature = "x11"))]
mod x11;

use std::{env, ffi::OsString, io};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::{
    ServiceExt,
    model::{CallToolResult, ContentBlock},
    transport::stdio,
};
#[cfg(any(test, all(target_os = "linux", feature = "wayland")))]
use serde_json::json;

use fixture::Fixture;
#[cfg(all(target_os = "linux", feature = "wayland"))]
use ollama::Ollama;
#[cfg(all(test, target_os = "linux", feature = "desktop"))]
use tools::desktop_observation;
use tools::{DesktopServer, Mode};

const LINUX_DESKTOP_BUILD_GUIDANCE: &str = "Use the Linux desktop build, or build from source with `cargo build --locked --features desktop`. Use --desktop-ui for the panel and --desktop-mcp in the client registration.";

fn status_only_guidance() -> &'static str {
    if cfg!(all(target_os = "linux", feature = "desktop")) {
        "This connection only serves status. Add --desktop-mcp to the MCP server arguments and reconnect the client."
    } else if cfg!(target_os = "linux") {
        LINUX_DESKTOP_BUILD_GUIDANCE
    } else if cfg!(target_os = "macos") {
        "Register the MCP executable from Desktop-MCP-Share.app with --macos-mcp and reconnect the client."
    } else {
        "Use --fixture to try the bundled sample image, or connect a supported Linux or macOS desktop build for live sharing."
    }
}

// Base64 expands three bytes to four. Leave room for the JSON-RPC
// envelope, metadata, and the SDK's default 16 MiB receive limit.
const MAX_SCREENSHOT_BYTES: usize = 12 * 1024 * 1024 - 64 * 1024;

fn screenshot_result(png: &[u8], metadata: serde_json::Value) -> CallToolResult {
    if png.len() > MAX_SCREENSHOT_BYTES {
        return oversized_screenshot();
    }
    CallToolResult::success(vec![
        ContentBlock::image(STANDARD.encode(png), "image/png"),
        ContentBlock::text(metadata.to_string()),
    ])
}

fn oversized_screenshot() -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(
        "The screenshot exceeds the transport size limit. Try a lower resolution display or use describe_screen.",
    )])
}

#[cfg(test)]
#[test]
fn screenshot_payload_stays_inside_the_stdio_receive_default() {
    let png = vec![0; MAX_SCREENSHOT_BYTES + 1];
    let metadata = json!({"frame_id":"bounded", "source":"fixture"});
    let legal = screenshot_result(&png[..MAX_SCREENSHOT_BYTES], metadata.clone());
    let wire = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":legal})).unwrap();
    assert!(wire.len() + 1 < 16 * 1024 * 1024);
    let oversized = screenshot_result(&png, metadata);
    assert_eq!(oversized.is_error, Some(true));
    assert!(serde_json::to_vec(&oversized).unwrap().len() < 1024);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    if matches!(args.as_slice(), [flag] if flag == "--help" || flag == "-h") {
        print_help();
        return Ok(());
    }
    if matches!(args.as_slice(), [flag] if flag == "--version") {
        println!(
            "{} {}",
            env!("CARGO_PKG_NAME"),
            option_env!("DESKTOP_MCP_DEB_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
        );
        return Ok(());
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    if let [arg, executable] = args.as_slice()
        && arg == "--supervise-ollama"
    {
        return Ok(ollama_supervisor::run(executable)?);
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    if let [arg] = args.as_slice() {
        if arg == "--desktop-ui" {
            return Ok(desktop::run()?);
        }
        if arg == "--keyboard-watch" {
            return Ok(desktop::watch_keyboard()?);
        }
    }
    run_cli(&args)
}

fn print_help() {
    println!("Linux Desktop MCP\n\nUsage: linux-desktop-mcp [OPTION]\n");
    println!("  (no option)                        Serve disconnected MCP status over stdio");
    println!("  --fixture                          Serve the bundled sample image over MCP stdio");
    println!("  --fixture-image PATH               Serve a local PNG over MCP stdio");
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    {
        println!("  --desktop-ui                       Open the Linux desktop sharing panel");
        println!(
            "  --desktop-mcp                      Connect an MCP client to the panel over stdio"
        );
    }
    #[cfg(all(target_os = "linux", feature = "x11"))]
    {
        println!("  --list-x11-monitors                List X11 monitors for capture");
        println!("  --capture-x11 MONITOR [--describe]  Capture an X11 monitor to stdout");
    }
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    println!("  --capture-wayland [--describe]      Capture a Wayland screen to stdout");
    #[cfg(feature = "macos")]
    println!("  --macos-mcp [PANEL_PATH]             Open an MCP connection to the macOS panel");
    println!("  --version                          Print the build version");
    println!("  --help, -h                         Show this help");
}

#[tokio::main(flavor = "current_thread")]
async fn run_cli(args: &[OsString]) -> Result<(), Box<dyn std::error::Error>> {
    let mode = match args {
        [] => Mode::Default,
        [arg] if arg == "--fixture" => Mode::Fixture {
            budget: natural::VisionBudget::default(),
            frame: Fixture::bundled(),
        },
        [arg, path] if arg == "--fixture-image" => Mode::Fixture {
            budget: natural::VisionBudget::default(),
            frame: Fixture::load(path.as_ref())?,
        },
        #[cfg(all(target_os = "linux", feature = "desktop"))]
        [arg] if arg == "--desktop-mcp" => Mode::Desktop,
        #[cfg(all(target_os = "linux", not(feature = "desktop")))]
        [arg] if arg == "--desktop-mcp" || arg == "--desktop-ui" => {
            return Err(LINUX_DESKTOP_BUILD_GUIDANCE.into());
        }
        #[cfg(all(target_os = "linux", feature = "desktop"))]
        [arg] if arg == "--x11-key-hold-worker" => return Ok(x11::key_holds::run_worker().await?),
        #[cfg(feature = "macos")]
        [arg] if arg == "--macos-mcp" => Mode::Macos(macos::Desktop::new(
            env::current_exe()?
                .canonicalize()?
                .with_file_name("DesktopMCPShare"),
        )?),
        #[cfg(feature = "macos")]
        [arg, panel] if arg == "--macos-mcp" => Mode::Macos(macos::Desktop::new(panel.into())?),
        [arg] if arg == "--capture-wayland" => return capture_wayland(false).await,
        [arg, output] if arg == "--capture-wayland" && output == "--describe" => {
            return capture_wayland(true).await;
        }
        #[cfg(all(target_os = "linux", feature = "x11"))]
        [arg] if arg == "--list-x11-monitors" => return x11::list_monitors().await,
        #[cfg(all(target_os = "linux", feature = "x11"))]
        [arg, monitor] if arg == "--capture-x11" => {
            return x11::capture(monitor, false).await;
        }
        #[cfg(all(target_os = "linux", feature = "x11"))]
        [arg, monitor, output] if arg == "--capture-x11" && output == "--describe" => {
            return x11::capture(monitor, true).await;
        }
        #[cfg(not(all(target_os = "linux", feature = "x11")))]
        [arg, ..] if arg == "--list-x11-monitors" || arg == "--capture-x11" => {
            return Err("X11 capture requires Linux and a build with `--features x11`.".into());
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unrecognised options. Run `linux-desktop-mcp --help` to see the options in this build.",
            )
            .into());
        }
    };
    #[cfg(feature = "macos")]
    let macos = match &mode {
        Mode::Macos(desktop) => Some(desktop.clone()),
        _ => None,
    };
    let result = async {
        let (reader, writer) = stdio();
        let disconnected = tokio_util::sync::CancellationToken::new();
        let server = DesktopServer::new(mode);
        #[cfg(all(target_os = "linux", feature = "desktop"))]
        let cleanup = {
            let holds = server.key_holds.clone();
            let disconnected = disconnected.clone();
            tokio::spawn(async move {
                disconnected.cancelled().await;
                holds.close().await;
            })
        };
        let result: Result<(), Box<dyn std::error::Error>> = async {
            server
                .serve_with_ct(
                    (
                        stdio_lifetime::CancelOnEof::new(reader, disconnected.clone()),
                        writer,
                    ),
                    disconnected.clone(),
                )
                .await?
                .waiting()
                .await?;
            Ok(())
        }
        .await;
        #[cfg(all(target_os = "linux", feature = "desktop"))]
        {
            disconnected.cancel();
            let _ = cleanup.await;
        }
        result?;
        Ok(())
    }
    .await;
    #[cfg(feature = "macos")]
    if let Some(desktop) = macos {
        desktop.stop().await;
    }
    result
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
async fn capture_wayland(describe: bool) -> Result<(), Box<dyn std::error::Error>> {
    use io::{IsTerminal, Write};

    if !describe && io::stdout().is_terminal() {
        return Err("Redirect stdout to a PNG file to receive the captured frame.".into());
    }
    let ollama = describe.then(Ollama::from_env).transpose()?;
    let (info, png) = wayland::capture().await?;
    if let Some(ollama) = ollama {
        let description = ollama.describe(&info.frame_id, &png).await?;
        println!("{}", json!({"capture": info, "description": description}));
    } else {
        eprintln!("{}", json!(info));
        io::stdout().lock().write_all(&png)?;
    }
    Ok(())
}

#[cfg(not(all(target_os = "linux", feature = "wayland")))]
async fn capture_wayland(_describe: bool) -> Result<(), Box<dyn std::error::Error>> {
    Err("Wayland capture requires Linux and a build with `--features wayland`.".into())
}
