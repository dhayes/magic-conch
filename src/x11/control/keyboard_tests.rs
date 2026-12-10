use std::{env, process::Stdio};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};
use x11rb_async::{
    connection::Connection as _,
    protocol::xproto::{self, ConnectionExt as _},
};

use super::{
    Control, Geometry, Sink,
    tests::{focus, text},
};
use crate::input::{Event, InputPace, dispatch};

/// Reproduce the X11 hierarchy observed on Cinnamon for GTK's Save As dialog:
/// the frame shadow extends off the root while the client starts exactly at x=0.
pub(super) async fn save_dialog_at_desktop_edge() -> Result<()> {
    let control = Control::open(
        Geometry {
            x: 0,
            y: 0,
            width: 500,
            height: 350,
        },
        true,
    )
    .await?;
    let conn = &control.connection;
    let frame = super::tests::window(&control, -10).await?;
    let client = conn.generate_id().await?;
    let proxy = conn.generate_id().await?;
    for (xid, parent, x, y, width, height) in [
        (client, frame, 10, 20, 130, 120),
        (proxy, client, -1, -1, 1, 1),
    ] {
        conn.create_window(
            0,
            xid,
            parent,
            x,
            y,
            width,
            height,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            0,
            &xproto::CreateWindowAux::new().event_mask(xproto::EventMask::KEY_PRESS),
        )
        .await?
        .check()
        .await?;
        conn.map_window(xid).await?.check().await?;
    }
    focus(&control, proxy).await?;
    let active = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .await?
        .reply()
        .await?
        .atom;
    conn.change_property(
        xproto::PropMode::REPLACE,
        control.root,
        active,
        xproto::AtomEnum::WINDOW,
        32,
        1,
        &client.to_ne_bytes(),
    )
    .await?
    .check()
    .await?;
    assert_eq!(control.focus().await, Some(proxy));
    let sink = control.sink();
    let plan = text("a", InputPace::Immediate);
    sink.prepare(&plan, Some(proxy.into())).await?;
    dispatch(&sink, plan, std::future::pending(), || Ok(())).await?;
    let mut delivered = false;
    while let Some(event) = conn.poll_for_event()? {
        if let x11rb_async::protocol::Event::KeyPress(press) = event {
            delivered |= press.event == proxy;
        }
    }
    assert!(delivered, "the shared dialog should receive the key");
    conn.configure_window(client, &xproto::ConfigureWindowAux::new().x(9))
        .await?
        .check()
        .await?;
    assert!(
        control.focus().await.is_none(),
        "client itself crosses the grant"
    );
    conn.configure_window(client, &xproto::ConfigureWindowAux::new().x(10))
        .await?
        .check()
        .await?;
    conn.configure_window(frame, &xproto::ConfigureWindowAux::new().x(360))
        .await?
        .check()
        .await?;
    assert!(
        control.focus().await.is_none(),
        "on-root frame crosses the grant"
    );
    conn.configure_window(frame, &xproto::ConfigureWindowAux::new().x(10))
        .await?
        .check()
        .await?;
    let evidence = crate::input::KeyboardFocus {
        leaf: proxy,
        managed_window: Some(client),
    };
    let plan = text("b", InputPace::Immediate);
    sink.prepare(&plan, Some(evidence)).await?;
    let replacement = super::tests::window(&control, 170).await?;
    conn.reparent_window(proxy, replacement, 0, 0)
        .await?
        .check()
        .await?;
    focus(&control, proxy).await?;
    // Even a stale WM active-window property naming the old client cannot
    // make a reparented focus proxy part of that client again.
    assert!(sink.send(Event::Key(0x62, true)).await.is_err());
    conn.change_property(
        xproto::PropMode::REPLACE,
        control.root,
        active,
        xproto::AtomEnum::WINDOW,
        32,
        1,
        &replacement.to_ne_bytes(),
    )
    .await?
    .check()
    .await?;
    assert!(sink.prepare(&plan, Some(evidence)).await.is_err());
    assert!(sink.send(Event::Key(0x62, true)).await.is_err());
    while let Some(event) = conn.poll_for_event()? {
        assert!(
            !matches!(event, x11rb_async::protocol::Event::KeyPress(_)),
            "stale keyboard evidence must send no key to the replacement"
        );
    }
    sink.prepare(
        &plan,
        Some(crate::input::KeyboardFocus {
            leaf: proxy,
            managed_window: Some(replacement),
        }),
    )
    .await?;
    conn.destroy_window(replacement).await?.check().await?;
    conn.delete_property(control.root, active)
        .await?
        .check()
        .await?;
    conn.destroy_window(frame).await?.check().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "changes keyboard settings on a dedicated Xvfb display"]
async fn x11_keyboard_text_on_virtual_display() -> Result<()> {
    ensure!(
        env::var("DESKTOP_MCP_XVFB_LAYOUT_TEST").as_deref() == Ok("1")
            && env::var("DESKTOP_MCP_XVFB_DISPLAY")
                .ok()
                .is_some_and(|name| env::var("DISPLAY").as_deref() == Ok(&name)),
        "Run this test on a dedicated Xvfb display"
    );
    let control = Control::open(
        Geometry {
            x: 0,
            y: 0,
            width: 320,
            height: 200,
        },
        true,
    )
    .await?;
    for (layout, variant, mode, input, expected) in [
        ("us", "", "normal", "A@{}", Some("A@{}")),
        ("de", "", "normal", "@{}Ω", Some("@{}Ω")),
        ("de", "", "cancel", "Ω", Some("")),
        ("fr", "", "normal", "é@{}", Some("é@{}")),
        ("fr", "", "caps", "é", None),
        ("fr", "", "caps", "É", Some("É")),
        ("us", "", "normal", "book", Some("book")),
        ("us", "", "slow", "book", None),
        ("us", "", "bounce", "book", None),
        ("us", "", "repeat", "abc", Some("abc")),
        ("us", "intl", "compose", "e", Some("é")),
    ] {
        let mut child = Command::new("/usr/bin/python3")
            .args([
                "-I",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/x11_keyboard_field.py"
                ),
                layout,
                variant,
                mode,
            ])
            .env("GDK_BACKEND", "x11")
            .env("GTK_IM_MODULE", "simple")
            .env("NO_AT_BRIDGE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let xid = timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await??
            .context("GTK keyboard fixture did not open")?
            .parse()?;
        focus(&control, xid).await?;
        if mode == "compose" {
            let dead_acute = control.keymap().await?.find(0xfe51)?.code;
            control
                .fake_batch(&[
                    (xproto::KEY_PRESS_EVENT, dead_acute),
                    (xproto::KEY_RELEASE_EVENT, dead_acute),
                ])
                .await?;
            tokio::time::sleep(crate::handoff::IDLE + std::time::Duration::from_millis(100)).await;
        }
        let pace = if mode == "repeat" {
            InputPace::Slow
        } else {
            InputPace::Immediate
        };
        let sink = control.sink();
        let plan = text(input, pace);
        let prepared = sink.prepare(&plan, Some(xid.into())).await;
        if mode == "cancel" {
            prepared?;
            let map = control.input_keymap().await?;
            let key = map.find(0x010003a9)?;
            ensure!(
                key.modifiers.iter().flatten().count() == 2,
                "The test needs a Shift+AltGr character"
            );
            // Interrupt at the native boundary after both generated modifiers
            // were applied and before the base key is submitted.
            {
                let mut state = sink.action.lock().await;
                sink.press_modifiers(&mut state, xid.into(), &map, key, None)
                    .await?;
            }
            let held = control.connection.query_keymap().await?.reply().await?.keys;
            for code in key.modifiers.into_iter().flatten() {
                ensure!(
                    held[usize::from(code / 8)] & (1 << (code % 8)) != 0,
                    "The expected native modifier was not held"
                );
            }
            sink.release(Event::Key(0x010003a9, true)).await?;
        } else if expected.is_some() {
            prepared?;
            dispatch(&sink, plan, std::future::pending(), || Ok(())).await?;
        } else {
            let error = prepared
                .expect_err("Expected a preflight refusal")
                .to_string();
            let reason = if mode == "caps" {
                "active keyboard layout"
            } else {
                "Slow Keys or Bounce Keys"
            };
            ensure!(error.contains(reason), "{layout} {mode}: {error}");
        }
        ensure!(
            control.connection.query_keymap().await?.reply().await?.keys == [0; 32],
            "{layout} {mode}: keyboard state leaked after dispatch"
        );
        child.stdin.take().unwrap().write_all(b"read\n").await?;
        let actual = timeout(std::time::Duration::from_secs(3), lines.next_line())
            .await??
            .context("GTK keyboard fixture returned no text")?;
        assert_eq!(
            actual,
            expected.unwrap_or_default(),
            "{layout} {variant} {mode}"
        );
        ensure!(child.wait().await?.success(), "GTK keyboard fixture failed");
    }
    Ok(())
}
