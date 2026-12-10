//! Public window information in pixels of the granted display. Native
//! identifiers and provider handles stay inside the sharing panel.
use crate::verification::Region;
use serde::Serialize;

/// A provider supplies verified observations and private identities. The panel
/// exchanges those identities for short-lived public refs at delivery time.
pub(crate) struct DesktopSnapshot<R> {
    pub display_name: Option<String>,
    pub size_px: [i32; 2],
    pub windows: Vec<DesktopWindow>,
    pub items: Vec<ShellItem<R>>,
    pub coverage_reasons: Vec<&'static str>,
}

pub(crate) struct ShellItem<R> {
    pub identity: R,
    pub name: Option<String>,
    pub shared_bounds_px: Region,
    pub role: &'static str,
    pub minimized_app: Option<String>,
    pub window_count: Option<usize>,
}

#[derive(Serialize)]
pub(crate) struct PanelItem {
    #[serde(rename = "ref")]
    pub target_ref: String,
    pub name: Option<String>,
    pub shared_bounds_px: Region,
    pub role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_count: Option<usize>,
}

#[derive(Debug, Serialize)]
pub(crate) struct DesktopWindow {
    pub app: Option<String>,
    pub focused: Option<bool>,
    pub state: WindowState,
    pub visibility: WindowVisibility,
    pub size_px: [i32; 2],
    pub shared_bounds_px: Region,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WindowState {
    Normal,
    Maximized,
    Fullscreen,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WindowVisibility {
    FullyVisible,
    PartiallyVisible,
}
