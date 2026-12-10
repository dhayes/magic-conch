use std::sync::Arc;

use serde::Deserialize;

use super::*;
use crate::x11::{DockSurface, Sharing};

const CINNAMON_SERVICE: &str = "org.linuxdesktopmcp.CinnamonOverview1";
const CINNAMON_PATH: &str = "/org/linuxdesktopmcp/CinnamonOverview1";
const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const MAX_ITEMS: usize = 32;
const MAX_DOCK_NODES: usize = 96;
const SHELL_BUDGET: Duration = Duration::from_millis(900);
const SHELL_CHANGED: &str = "The desktop control changed. Inspect the desktop again.";

#[derive(Clone)]
pub(in crate::desktop) struct ShellRef(Reference);

#[derive(Clone)]
enum Reference {
    Cinnamon {
        owner: String,
        epoch: uuid::Uuid,
        scope: AccessibilityScope,
        item: CinnamonItem,
    },
    Dock {
        dock: DockSurface,
        tree: Arc<Tree>,
        window: OwnedObjectPath,
        node: OwnedObjectPath,
        name: String,
        role: &'static str,
        bounds: Region,
    },
}

pub(in crate::desktop) struct ShellInspection {
    pub(in crate::desktop) items: Vec<ShellItem>,
    pub(in crate::desktop) partial_reason: Option<&'static str>,
}

type ShellItem = crate::observation::desktop::ShellItem<ShellRef>;

pub(in crate::desktop) struct ShellTarget {
    pub(in crate::desktop) scope: AccessibilityScope,
    pub(in crate::desktop) matched: MatchedControl,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CinnamonOverview {
    epoch: uuid::Uuid,
    partial: bool,
    items: Vec<CinnamonItem>,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CinnamonItem {
    id: String,
    name: String,
    role: CinnamonRole,
    bounds: [i32; 4],
    subject: String,
    app_name: Option<String>,
    xids: Vec<u32>,
    minimized: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CinnamonRole {
    Button,
    MenuItem,
    TaskbarItem,
    TaskbarGroup,
    TaskbarWindow,
}

impl CinnamonRole {
    fn name(self) -> &'static str {
        match self {
            Self::Button => "button",
            Self::MenuItem => "menu_item",
            Self::TaskbarItem => "taskbar_item",
            Self::TaskbarGroup => "taskbar_group",
            Self::TaskbarWindow => "taskbar_window",
        }
    }

    fn is_taskbar(self) -> bool {
        matches!(
            self,
            Self::TaskbarItem | Self::TaskbarGroup | Self::TaskbarWindow
        )
    }
}

impl CinnamonItem {
    fn valid(&self, scope: &AccessibilityScope) -> bool {
        let count = self.xids.len();
        let app_name_valid = if self.role.is_taskbar() {
            self.app_name.as_deref().is_some_and(valid_label)
        } else {
            self.app_name.is_none()
        };
        self.id.parse::<u32>().is_ok()
            && valid_label(&self.name)
            && self.subject.len() <= 960
            && app_name_valid
            && count <= MAX_ITEMS
            && self.xids.iter().all(|&xid| xid != 0)
            && self.xids.windows(2).all(|pair| pair[0] < pair[1])
            && (!self.minimized || self.role.is_taskbar() && count == 1)
            && match self.role {
                CinnamonRole::TaskbarItem => count <= 1,
                CinnamonRole::TaskbarGroup => count > 1,
                CinnamonRole::TaskbarWindow => count == 1,
                _ => count == 0,
            }
            && shared_bounds(self.screen_bounds(), scope).is_some()
    }

    fn screen_bounds(&self) -> Geometry {
        let [x, y, width, height] = self.bounds;
        Geometry {
            x,
            y,
            width,
            height,
        }
    }
}

fn valid_label(name: &str) -> bool {
    !name.is_empty() && name.len() <= 480 && !name.chars().any(char::is_control)
}

async fn read_cinnamon(scope: &AccessibilityScope) -> LookupResult<(String, CinnamonOverview)> {
    let bus = Connection::session().await.map_err(|_| BUS_ERROR)?;
    let owner: String = call(
        &bus,
        DBUS,
        DBUS_PATH,
        DBUS,
        "GetNameOwner",
        &(CINNAMON_SERVICE,),
    )
    .await
    .map_err(|_| BUS_ERROR)?;
    if !owner.starts_with(':') {
        return Err(SCOPE_ERROR);
    }
    let pid: u32 = call(
        &bus,
        DBUS,
        DBUS_PATH,
        DBUS,
        "GetConnectionUnixProcessID",
        &(owner.as_str(),),
    )
    .await
    .map_err(|_| BUS_ERROR)?;
    if pid != scope.pid {
        return Err(SCOPE_ERROR);
    }
    let screen = scope.monitor;
    let snapshot: String = call(
        &bus,
        &owner,
        CINNAMON_PATH,
        CINNAMON_SERVICE,
        "Inspect",
        &((screen.x, screen.y, screen.width, screen.height),),
    )
    .await
    .map_err(|_| TREE_ERROR)?;
    let view: CinnamonOverview = serde_json::from_str(&snapshot).map_err(|_| TREE_ERROR)?;
    let mut ids = HashSet::new();
    if view.items.len() > MAX_ITEMS
        || view
            .items
            .iter()
            .any(|item| !item.valid(scope) || !ids.insert(&item.id))
    {
        return Err(TREE_ERROR);
    }
    Ok((owner, view))
}

pub(in crate::desktop) async fn inspect_shell(
    sharing: &Sharing,
    docks: &[DockSurface],
) -> ShellInspection {
    let _trace = crate::desktop::diagnostics::Span::begin("shell inventory");
    let deadline = tokio::time::Instant::now() + SHELL_BUDGET;
    let scope = tokio::time::timeout_at(deadline, sharing.cinnamon_scope())
        .await
        .ok()
        .and_then(Result::ok);
    let cinnamon = tokio::time::timeout_at(deadline, async {
        let scope = scope.as_ref().ok_or(SCOPE_ERROR)?;
        let (owner, view) = read_cinnamon(scope).await?;
        if sharing.cinnamon_scope().await.map_err(|_| SCOPE_ERROR)? != *scope {
            return Err(SCOPE_ERROR);
        }
        let items = view
            .items
            .into_iter()
            .map(|item| {
                let shared_bounds_px =
                    shared_bounds(item.screen_bounds(), scope).ok_or(SCOPE_ERROR)?;
                Ok(ShellItem {
                    name: Some(item.name.clone()),
                    role: item.role.name(),
                    shared_bounds_px,
                    minimized_app: if item.minimized {
                        item.app_name.clone()
                    } else {
                        None
                    },
                    window_count: item.role.is_taskbar().then_some(item.xids.len()),
                    identity: ShellRef(Reference::Cinnamon {
                        owner: owner.clone(),
                        epoch: view.epoch,
                        scope: scope.clone(),
                        item,
                    }),
                })
            })
            .collect::<LookupResult<Vec<_>>>()?;
        Ok::<_, &'static str>(ShellInspection {
            items,
            partial_reason: view.partial.then_some("cinnamon_panel_partial"),
        })
    })
    .await;
    if let Ok(Ok(view)) = cinnamon {
        return view;
    }

    let mut items = Vec::new();
    for dock in docks {
        let found = tokio::time::timeout_at(deadline, inspect_dock(sharing, dock)).await;
        if let Ok(Ok(found)) = found {
            items.extend(found.into_iter().take(MAX_ITEMS - items.len()));
            if items.len() >= MAX_ITEMS {
                break;
            }
        } else if found.is_err() {
            break;
        }
    }
    // A native X11 dock is visible evidence for a panel or toolbar, but does
    // not identify minimized-window associations or compositor-only items.
    let partial_reason = match (scope.is_some(), items.is_empty()) {
        (true, _) => "cinnamon_provider_unavailable",
        (false, true) => "shell_items_unavailable",
        (false, false) => "shell_items_partial",
    };
    ShellInspection {
        items,
        partial_reason: Some(partial_reason),
    }
}

pub(in crate::desktop) async fn resolve_shell(
    sharing: &Sharing,
    reference: &ShellRef,
    pointer_arrived: bool,
) -> Result<ShellTarget, String> {
    let _trace = crate::desktop::diagnostics::Span::begin("shell reference check");
    tokio::time::timeout(SHELL_BUDGET, async {
        match &reference.0 {
            Reference::Cinnamon {
                owner,
                epoch,
                scope,
                item,
            } => {
                let current = sharing.cinnamon_scope().await.map_err(|_| SHELL_CHANGED)?;
                if &current != scope {
                    return Err(SHELL_CHANGED);
                }
                let (sender, view) = read_cinnamon(&current).await?;
                if &sender != owner || &view.epoch != epoch || !view.items.contains(item) {
                    return Err(SHELL_CHANGED);
                }
                let bounds = shared_bounds(item.screen_bounds(), scope).ok_or(SHELL_CHANGED)?;
                if pointer_arrived {
                    sharing
                        .recheck_cinnamon_pointer(scope, bounds)
                        .await
                        .map_err(|_| SHELL_CHANGED)?;
                }
                let window = OwnedObjectPath::try_from("/org/linuxdesktopmcp/CinnamonOverview1")
                    .map_err(|_| TREE_ERROR)?;
                let node = OwnedObjectPath::try_from(format!("{window}/item_{}", item.id))
                    .map_err(|_| TREE_ERROR)?;
                Ok(ShellTarget {
                    scope: current,
                    matched: MatchedControl {
                        control: AccessibleControl {
                            name: item.name.clone(),
                            role: item.role.name().to_owned(),
                            state: ControlState::Enabled,
                            bounds,
                        },
                        identity: ControlIdentity {
                            application: owner.clone(),
                            window,
                            node,
                            thumbnail: None,
                        },
                        preceding: Vec::new(),
                    },
                })
            }
            Reference::Dock {
                dock,
                tree,
                window,
                node,
                name,
                role,
                bounds,
            } => {
                let native = sharing
                    .desktop_overview()
                    .await
                    .map_err(|_| SHELL_CHANGED)?;
                let current = native
                    .docks
                    .iter()
                    .find(|current| *current == dock)
                    .ok_or(SHELL_CHANGED)?;
                let scope = dock_scope(sharing, current);
                let (surface, origin) = tree.find_verified_dock(&scope).await?;
                if &surface != window {
                    return Err(SHELL_CHANGED);
                }
                let Some((matched, _)) =
                    dock_target(current, &scope, tree, window, origin, node).await?
                else {
                    return Err(SHELL_CHANGED);
                };
                if &matched.control.name != name
                    || matched.control.role != *role
                    || &matched.control.bounds != bounds
                {
                    return Err(SHELL_CHANGED);
                }
                if pointer_arrived {
                    sharing
                        .recheck_dock_pointer(current)
                        .await
                        .map_err(|_| SHELL_CHANGED)?;
                }
                Ok(ShellTarget { scope, matched })
            }
        }
    })
    .await
    .map_err(|_| SHELL_CHANGED.to_owned())?
    .map_err(str::to_owned)
}

fn dock_scope(sharing: &Sharing, dock: &DockSurface) -> AccessibilityScope {
    AccessibilityScope {
        xid: dock.xid,
        pid: dock.pid,
        focus: dock.xid,
        monitor: sharing.monitor().geometry,
        window: dock.window,
        content: None,
        frame: None,
        title: None,
        wm_frame: None,
    }
}

async fn dock_target(
    dock: &DockSurface,
    scope: &AccessibilityScope,
    tree: &Tree,
    window: &OwnedObjectPath,
    origin: (i32, i32),
    node: &OwnedObjectPath,
) -> LookupResult<Option<(MatchedControl, &'static str)>> {
    let (role, state) = tree.role_and_state(node.as_str()).await?;
    let Some(kind @ ("button" | "menu_item" | "toggle_button")) = control_role(role, state) else {
        return Ok(None);
    };
    if !state.is_showing() || state.control_state() != ControlState::Enabled {
        return Ok(None);
    }
    let screen = tree.extents(node.as_str(), SCREEN).await?;
    let Some(bounds) = shared_bounds(screen, scope) else {
        return Ok(None);
    };
    if !scope.contains_visible(&dock.visible, bounds) {
        return Ok(None);
    }
    let Some(parents) = tree.visible_parents(window, node).await? else {
        return Ok(None);
    };
    tree.verify_control(window, node, &parents, screen, origin)
        .await?;
    tree.check_click_descendants(node, bounds, scope, kind)
        .await?;
    let name: String = tree.property(node.as_str(), "Name").await?;
    let name = name.trim();
    if !name.is_empty() && !valid_label(name) {
        return Ok(None);
    }
    Ok(Some((
        tree.matched_control(
            window,
            node.clone(),
            AccessibleControl {
                name: name.to_owned(),
                role: kind.to_owned(),
                state: ControlState::Enabled,
                bounds,
            },
        ),
        kind,
    )))
}

impl Tree {
    async fn find_verified_dock(
        &self,
        scope: &AccessibilityScope,
    ) -> LookupResult<(OwnedObjectPath, (i32, i32))> {
        // Only callers with independent native DOCK evidence can use these
        // roles to identify the provider's top-level surface.
        self.find_window_matching(scope, |role| is_window(role) || matches!(role, 39 | 63))
            .await
    }
}

async fn inspect_dock(sharing: &Sharing, dock: &DockSurface) -> LookupResult<Vec<ShellItem>> {
    let scope = dock_scope(sharing, dock);
    let tree = Arc::new(Tree::connect(&scope).await?);
    let (window, origin) = tree.find_verified_dock(&scope).await?;
    let mut pending = VecDeque::from([(window.clone(), 0)]);
    let mut seen = HashSet::from([window.clone()]);
    let mut items = Vec::new();
    while let Some((node, depth)) = pending.pop_front() {
        if depth != 0 {
            let (role, state) = tree.role_and_state(node.as_str()).await?;
            if !searchable_branch(role, state) || state.has(EDITABLE) {
                continue;
            }
            if let Ok(Some((matched, kind))) =
                dock_target(dock, &scope, &tree, &window, origin, &node).await
            {
                let name = matched.control.name;
                items.push(ShellItem {
                    identity: ShellRef(Reference::Dock {
                        dock: dock.clone(),
                        tree: tree.clone(),
                        window: window.clone(),
                        node: node.clone(),
                        name: name.clone(),
                        role: kind,
                        bounds: matched.control.bounds,
                    }),
                    name: (!name.is_empty()).then_some(name),
                    role: kind,
                    shared_bounds_px: matched.control.bounds,
                    minimized_app: None,
                    window_count: None,
                });
                if items.len() >= MAX_ITEMS {
                    break;
                }
                continue;
            }
        }
        if depth < 8 {
            for child in tree.children(node.as_str()).await? {
                if seen.len() >= MAX_DOCK_NODES {
                    break;
                }
                if seen.insert(child.clone()) {
                    pending.push_back((child, depth + 1));
                }
            }
        }
    }
    let layout = sharing.desktop_overview().await.map_err(|_| SCOPE_ERROR)?;
    if !layout.docks.contains(dock) {
        return Err(SCOPE_ERROR);
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn cinnamon_snapshot_refuses_off_display_and_ambiguous_minimized_evidence() {
        let monitor = Geometry {
            x: 1200,
            y: 0,
            width: 800,
            height: 600,
        };
        let scope = AccessibilityScope {
            xid: 2,
            pid: 3,
            focus: 2,
            monitor,
            window: monitor,
            content: None,
            frame: None,
            title: None,
            wm_frame: None,
        };
        let item = |bounds, xids, role, minimized| {
            serde_json::from_value::<CinnamonItem>(json!({
                "id": "1", "name": "Text Editor", "role": role, "bounds": bounds,
                "subject": "xed.desktop", "app_name": "Text Editor", "xids": xids, "minimized": minimized,
            }))
            .unwrap()
        };
        assert!(item([1220, 560, 40, 35], vec![4], "taskbar_item", true).valid(&scope));
        assert!(item([1220, 560, 40, 35], vec![4, 5], "taskbar_group", false).valid(&scope));
        assert!(item([1220, 560, 40, 35], vec![4], "taskbar_window", true).valid(&scope));
        assert!(!item([1220, 560, 40, 35], vec![4, 5], "taskbar_window", false).valid(&scope));
        assert!(!item([1220, 560, 40, 35], vec![4, 5], "taskbar_group", true).valid(&scope));
        assert!(!item([1220, 560, 40, 35], vec![4, 4], "taskbar_group", false).valid(&scope));
        assert!(!item([1190, 560, 40, 35], vec![4], "taskbar_item", true).valid(&scope));
    }
}
