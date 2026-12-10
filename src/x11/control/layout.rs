use anyhow::{Context as _, Result, ensure};
use futures_util::future::try_join_all;
use tokio::time::timeout;
use x11rb_async::{
    protocol::{
        randr::{self, ConnectionExt as _},
        xproto::Window,
    },
    rust_connection::RustConnection,
};

use super::{Control, X11_TIMEOUT};
use crate::x11::{Geometry, Monitor};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Layout {
    // RandR distinguishes a configuration update from a change of available resources.
    timestamp: u32,
    config_timestamp: u32,
    crtcs: Vec<Crtc>,
}

#[derive(Debug, PartialEq, Eq)]
struct Crtc {
    id: u32,
    geometry: Geometry,
    outputs: Vec<u32>,
    mode: u32,
    rotation: u16,
}

impl Layout {
    pub(super) fn config_timestamp(&self) -> u32 {
        self.config_timestamp
    }

    pub(super) async fn read(connection: &RustConnection, root: Window) -> Result<Self> {
        let resources = connection
            .randr_get_screen_resources_current(root)
            .await?
            .reply()
            .await?;
        let config = resources.config_timestamp;
        let mut crtcs = try_join_all(resources.crtcs.into_iter().map(|id| async move {
            let info = connection
                .randr_get_crtc_info(id, config)
                .await?
                .reply()
                .await?;
            ensure!(
                info.status == randr::SetConfig::SUCCESS,
                "The X11 monitor layout changed"
            );
            let mut outputs = info.outputs;
            outputs.sort_unstable();
            Ok::<_, anyhow::Error>(Crtc {
                id,
                geometry: Geometry {
                    x: info.x.into(),
                    y: info.y.into(),
                    width: info.width.into(),
                    height: info.height.into(),
                },
                outputs,
                mode: info.mode,
                rotation: info.rotation.into(),
            })
        }))
        .await?;
        crtcs.sort_unstable_by_key(|crtc| crtc.id);
        Ok(Self {
            timestamp: resources.timestamp,
            config_timestamp: config,
            crtcs,
        })
    }

    fn bind(&self, monitor: Monitor) -> Result<()> {
        let mut matches = self
            .crtcs
            .iter()
            .filter(|crtc| crtc.outputs.contains(&monitor.output));
        let crtc = matches
            .next()
            .context("The selected X11 output is no longer active")?;
        ensure!(
            matches.next().is_none()
                && crtc.mode != 0
                && crtc.outputs.len() == 1
                && crtc.geometry == monitor.geometry,
            "The selected X11 output or its geometry changed. Select the display again."
        );
        Ok(())
    }

    fn verify(&self, current: &Self) -> Result<()> {
        ensure!(
            self == current,
            "The X11 monitor configuration changed. Start sharing again."
        );
        Ok(())
    }
}

impl Control {
    pub(in crate::x11) fn bind_monitor(&self, monitor: Monitor) -> Result<()> {
        self.layout.bind(monitor)
    }

    pub(in crate::x11) async fn verify_layout(&self) -> Result<()> {
        let current = Layout::read(&self.connection, self.root).await?;
        self.layout.verify(&current)
    }

    pub(in crate::x11) async fn verify_capture_layout(&self) -> Result<()> {
        timeout(X11_TIMEOUT, self.verify_layout())
            .await
            .context("Timed out checking the X11 monitor configuration")?
    }

    #[cfg(test)]
    pub(in crate::x11) fn single_virtual_output(&self) -> Result<u32> {
        let outputs: Vec<_> = self
            .layout
            .crtcs
            .iter()
            .flat_map(|crtc| &crtc.outputs)
            .collect();
        ensure!(
            outputs.len() == 1,
            "The fixture requires a single Xvfb output"
        );
        Ok(*outputs[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(outputs: [u32; 2], timestamp: u32) -> Layout {
        Layout {
            timestamp,
            config_timestamp: 9,
            crtcs: outputs
                .into_iter()
                .enumerate()
                .map(|(i, output)| Crtc {
                    id: i as u32 + 1,
                    geometry: Geometry {
                        x: (800 * i) as i32,
                        y: 0,
                        width: 800,
                        height: 600,
                    },
                    outputs: vec![output],
                    mode: 12,
                    rotation: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn connector_swap_at_admission_or_after_capture_rejects_the_original_grant() {
        let original = layout([31, 32], 20);
        let selected = Monitor {
            output: 31,
            geometry: original.crtcs[0].geometry,
        };
        original.bind(selected).unwrap();
        let swapped = layout([32, 31], 20);
        assert!(swapped.bind(selected).is_err());
        assert!(original.verify(&swapped).is_err());
        assert!(original.verify(&layout([31, 32], 21)).is_err());
        original.verify(&layout([31, 32], 20)).unwrap();
    }
}
