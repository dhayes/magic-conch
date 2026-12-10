use std::{fs, os::unix::fs::MetadataExt as _};

use super::*;

impl Sharing {
    pub(crate) async fn cinnamon_scope(&self) -> Result<AccessibilityScope> {
        self.capture.check_layout().await?;
        timeout(X11_TIMEOUT, self.native.cinnamon_scope())
            .await
            .context("Timed out checking the Cinnamon window manager")?
    }

    pub(crate) async fn recheck_cinnamon_pointer(
        &self,
        scope: &AccessibilityScope,
        target: Region,
    ) -> Result<()> {
        ensure!(self.control_enabled(), "X11 sharing is view-only");
        let center = scope.monitor.display_region(target)?;
        let native = &self.native;
        timeout(
            X11_TIMEOUT,
            native.while_grabbed(native.check_cinnamon_pointer(scope, center)),
        )
        .await
        .context("Timed out checking the Cinnamon pointer destination")?
    }
}

impl Control {
    async fn check_cinnamon_pointer(
        &self,
        scope: &AccessibilityScope,
        target: Geometry,
    ) -> Result<()> {
        let pointer = self
            .connection
            .query_pointer(self.root)
            .await?
            .reply()
            .await?;
        ensure!(
            pointer.same_screen
                && pointer.child != 0
                && i32::from(pointer.root_x) == target.x + target.width / 2
                && i32::from(pointer.root_y) == target.y + target.height / 2
                && !pointer
                    .mask
                    .intersects(xproto::KeyButMask::SHIFT | xproto::KeyButMask::CONTROL),
            "The pointer is outside the Cinnamon target or a modifier is held"
        );
        let mut recipient = pointer.child;
        if self.local_window_pid(recipient).await.ok() != Some(scope.pid) {
            // XComposite's server-owned overlay is visible to QueryPointer and
            // omitted from the root QueryTree.
            let tree = self.window_tree(self.root).await?;
            ensure!(
                !tree.children.contains(&recipient)
                    && self.window_tree(recipient).await?.parent == self.root,
                "The Cinnamon control is intercepted by another X11 client"
            );
            let overlay = self
                .connection
                .query_pointer(recipient)
                .await?
                .reply()
                .await?;
            ensure!(
                overlay.same_screen,
                "The pointer is outside the Cinnamon stage"
            );
            recipient = overlay.child;
        }
        // A window manager-owned decoration can contain a foreign client.
        // Confirm the entire hit path within the Cinnamon compositor.
        for _ in 0..MAX_WINDOW_DEPTH {
            ensure!(
                recipient != 0 && self.local_window_pid(recipient).await.ok() == Some(scope.pid),
                "The Cinnamon control is intercepted by another X11 client"
            );
            let hit = self
                .connection
                .query_pointer(recipient)
                .await?
                .reply()
                .await?;
            ensure!(hit.same_screen, "The pointer is outside the Cinnamon stage");
            if hit.child == 0 {
                return Ok(());
            }
            recipient = hit.child;
        }
        anyhow::bail!("The Cinnamon pointer window hierarchy could not be verified");
    }

    async fn cinnamon_scope(&self) -> Result<AccessibilityScope> {
        self.check_screen().await?;
        let property = self.atom(b"_NET_SUPPORTING_WM_CHECK").await?;
        ensure!(
            property != 0,
            "Cinnamon window-manager evidence is unavailable"
        );
        let xid = self.supporting_window(self.root, property).await?;
        ensure!(
            xid != self.root
                && self.supporting_window(xid, property).await? == xid
                && self.window_tree(xid).await?.parent == self.root,
            "The X11 window manager could not be verified"
        );
        let pid = self.local_window_pid(xid).await?;
        let process = fs::metadata(format!("/proc/{pid}/exe"))?;
        let cinnamon = fs::metadata("/usr/bin/cinnamon")?;
        ensure!(
            process.dev() == cinnamon.dev()
                && process.ino() == cinnamon.ino()
                && self.supporting_window(self.root, property).await? == xid,
            "The X11 window manager is not the installed Cinnamon executable"
        );
        Ok(AccessibilityScope {
            xid,
            focus: xid,
            pid,
            monitor: self.geometry,
            window: self.geometry,
            content: None,
            frame: None,
            title: None,
            wm_frame: None,
        })
    }

    async fn supporting_window(&self, window: u32, property: u32) -> Result<u32> {
        let reply = self
            .connection
            .get_property(false, window, property, xproto::AtomEnum::WINDOW, 0, 1)
            .await?
            .reply()
            .await?;
        ensure!(
            reply.type_ == u32::from(xproto::AtomEnum::WINDOW)
                && reply.value_len == 1
                && reply.bytes_after == 0,
            "The X11 window manager identity is incomplete"
        );
        reply
            .value32()
            .and_then(|mut values| values.next())
            .filter(|&window| window != 0)
            .context("The X11 window manager has no support window")
    }
}
