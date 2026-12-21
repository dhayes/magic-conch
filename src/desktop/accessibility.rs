use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use zbus::{
    Connection,
    address::{Address, Transport},
    connection::Builder,
    zvariant::{DynamicDeserialize, DynamicType, OwnedObjectPath, OwnedValue, Value},
};

use crate::{
    observation::{AccessibleControl, ControlQuery, ControlState},
    verification::Region,
    x11::{AccessibilityScope, Geometry},
};

#[cfg(test)]
mod browser_tests;
mod inspection;

pub(super) use inspection::{
    ElementRef, InspectedNode, Inspection, ambiguity_candidates, inspect, resolve_element,
    unique_reference,
};

mod shell;
pub(super) use shell::{ShellRef, inspect_shell, resolve_shell};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const COLLECTION: &str = "org.a11y.atspi.Collection";
const ACTION: &str = "org.a11y.atspi.Action";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS_NAME: &str = "org.a11y.Bus";
const BUS_PATH: &str = "/org/a11y/bus";
const STATUS: &str = "org.a11y.Status";
const IS_ENABLED: &str = "IsEnabled";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const NULL: &str = "/org/a11y/atspi/null";

const SCREEN: u32 = 0;
const WINDOW: u32 = 1;
const ACTIVE: u32 = 1;
const DEFUNCT: u32 = 6;
const EDITABLE: u32 = 7;
const EXPANDABLE: u32 = 9;
const EXPANDED: u32 = 10;
const FOCUSABLE: u32 = 11;
const ENABLED: u32 = 8;
const ICONIFIED: u32 = 15;
const SELECTABLE: u32 = 22;
const SELECTED: u32 = 23;
const SENSITIVE: u32 = 24;
const SHOWING: u32 = 25;
const STALE: u32 = 27;
const VISIBLE: u32 = 30;
const PASSWORD_TEXT: u32 = 40;
const COMBO_BOX: u32 = 11;
const ICON: u32 = 26;
const MENU: u32 = 33;
const TABLE_CELL: u32 = 56;
const TREE_TABLE: u32 = 66;
const SECTION: u32 = 85;
const DOCUMENT_WEB: u32 = 95;

const LOOKUP_TIMEOUT: Duration = Duration::from_millis(850);
const COMPONENT_RETRY_DELAY: Duration = Duration::from_millis(75);
const MAX_APPLICATIONS: usize = 128;
const MAX_WINDOWS: usize = 32;
const MAX_NODES: usize = 256;
const MAX_COLLECTION_NODES: i32 = 1024;
const MAX_OWNERSHIP_NODES: usize = 8192;
const MAX_OWNERSHIP_DEPTH: usize = 64;
const MAX_DEPTH: usize = 24;
const MAX_MATCHES: usize = 8;
const MAX_NAME_BYTES: usize = 1024;
const MAX_REPLY_BYTES: usize = 128 * 1024;
const BUS_ERROR: &str = "Accessibility data is unavailable.";
const TREE_ERROR: &str = "The controls in the focused window could not be read reliably.";
const APP_ERROR: &str = "The focused app has not registered with desktop accessibility (AT-SPI). Use a screenshot for this window.";
const DISABLED_ERROR: &str = "Desktop accessibility (AT-SPI) is turned off and the focused app has not registered. Use a screenshot or enable desktop accessibility and retry with the app focused.";
pub(super) const ICON_GEOMETRY_GUIDANCE: &str = "The icon view does not expose verifiable positions for all its items. Use a screenshot to select an icon, or switch to a list view if the app offers one and inspect again.";
const SCOPE_ERROR: &str = "The focused window could not be identified in accessibility data.";
const INCOMPLETE_TREE: &str = "The focused window contains controls from another accessibility process. A complete lookup is unavailable.";

type ObjectRef = (String, OwnedObjectPath);
type LookupResult<T> = Result<T, &'static str>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Readiness {
    Unsupported,
    Unknown,
    DesktopDisabled,
    AppUnregistered,
    WindowUnresolved,
    ProviderRegistered,
}

impl Readiness {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::Unsupported => {
                "Focused-window accessibility readiness requires X11 display sharing."
            }
            Self::Unknown => {
                "Accessibility readiness is unknown. Use inspect_window once for controls in the intended focused app. Use pixels if that inspection cannot resolve a target and the image can help."
            }
            Self::DesktopDisabled => {
                "Desktop accessibility is off and the focused app has no provider. Enable desktop accessibility in the Sharing panel or use a screenshot."
            }
            Self::AppUnregistered => {
                "The focused app has no registered accessibility provider. If you just enabled desktop accessibility, wait briefly or reopen the app. Use a screenshot if needed."
            }
            Self::WindowUnresolved => {
                "The focused app has a provider, but its accessible window could not be matched to the shared window. Use a screenshot for this window. Check again after focus or readiness changes."
            }
            Self::ProviderRegistered => {
                "The focused shared window was identified in the app’s accessibility provider. Individual controls still require a live lookup."
            }
        }
    }
}

pub(super) async fn focused_readiness(
    sharing: &crate::x11::Sharing,
    exclude_panel: bool,
) -> Readiness {
    let check = async {
        let scope = sharing.accessibility_scope().await.ok()?;
        if exclude_panel && scope.pid == std::process::id() {
            return None;
        }
        let session = Connection::session().await.ok()?;
        let bus = connect_bus(&session).await.ok()?;
        let readiness = match find_application(&bus, scope.pid).await.ok()? {
            Some(application) => {
                let tree = Tree { bus, application };
                match tree.find_window(&scope).await {
                    Ok(_) => Readiness::ProviderRegistered,
                    Err(SCOPE_ERROR) => Readiness::WindowUnresolved,
                    Err(_) => Readiness::Unknown,
                }
            }
            None => match desktop_enabled(&session).await.ok()? {
                false => Readiness::DesktopDisabled,
                true => Readiness::AppUnregistered,
            },
        };
        sharing
            .recheck_accessibility_scope(&scope, &[])
            .await
            .ok()?;
        Some(readiness)
    };
    tokio::time::timeout(LOOKUP_TIMEOUT, check)
        .await
        .ok()
        .flatten()
        .unwrap_or(Readiness::Unknown)
}

/// Read the host preference for the local panel, independently of display sharing.
pub(super) async fn host_enabled() -> Option<bool> {
    tokio::time::timeout(LOOKUP_TIMEOUT, async {
        let session = Connection::session().await.ok()?;
        desktop_enabled(&session).await.ok()
    })
    .await
    .ok()
    .flatten()
}

async fn desktop_enabled(session: &Connection) -> LookupResult<bool> {
    let enabled: OwnedValue = call(
        session,
        BUS_NAME,
        BUS_PATH,
        PROPERTIES,
        "Get",
        &(STATUS, IS_ENABLED),
    )
    .await
    .map_err(|_| BUS_ERROR)?;
    bool::try_from(enabled).map_err(|_| BUS_ERROR)
}

// Only the local sharing panel calls this function. IsEnabled is the desktop
// preference and is separate from the screen reader setting.
pub(super) async fn enable_desktop() -> LookupResult<()> {
    // A settings service can acknowledge a write while its desktop session
    // is still loading an older preference. Report what survives that load.
    let settle = Duration::from_millis(650);
    let enable = async {
        let session = Connection::session()
            .await
            .map_err(|_| "Could not reach the desktop accessibility service. Check your desktop’s accessibility settings.")?;
        if desktop_enabled(&session).await != Ok(true) {
            call::<_, ()>(
                &session,
                BUS_NAME,
                BUS_PATH,
                PROPERTIES,
                "Set",
                &(STATUS, IS_ENABLED, Value::Bool(true)),
            )
            .await
            .map_err(|_| "Could not enable desktop accessibility. Check your desktop’s accessibility settings and try again.")?;
        }
        tokio::time::sleep(settle).await;
        match desktop_enabled(&session).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(
                "Desktop accessibility is still off. After your desktop finishes starting, choose Enable desktop accessibility again.",
            ),
            Err(_) => Err(
                "Could not confirm the desktop accessibility setting. Check your desktop’s accessibility settings.",
            ),
        }
    };
    tokio::time::timeout(LOOKUP_TIMEOUT + settle, enable)
        .await
        .map_err(|_| "The accessibility setting did not respond in time. Check your desktop’s accessibility settings.")?
}

pub(super) struct MatchedControl {
    pub(super) control: AccessibleControl,
    identity: ControlIdentity,
}

#[derive(PartialEq, Eq)]
struct ControlIdentity {
    application: String,
    window: OwnedObjectPath,
    node: OwnedObjectPath,
}

impl MatchedControl {
    pub(super) fn same_target(&self, other: &Self) -> bool {
        self.identity == other.identity && self.control == other.control
    }

    #[cfg(test)]
    pub(super) fn for_test(control: AccessibleControl, object: &str) -> Self {
        Self {
            control,
            identity: ControlIdentity {
                application: ":1.1".to_owned(),
                window: OwnedObjectPath::try_from("/fixture/window").unwrap(),
                node: OwnedObjectPath::try_from(object).unwrap(),
            },
        }
    }
}

pub(super) async fn lookup(
    scope: &AccessibilityScope,
    query: &ControlQuery,
    for_click: bool,
) -> Result<Vec<MatchedControl>, String> {
    tokio::time::timeout(LOOKUP_TIMEOUT, lookup_focused(scope, query, for_click))
        .await
        .map_err(|_| "The accessibility lookup timed out.")?
        .map_err(str::to_owned)
}

async fn lookup_focused(
    scope: &AccessibilityScope,
    query: &ControlQuery,
    for_click: bool,
) -> LookupResult<Vec<MatchedControl>> {
    let tree = Tree::connect(scope).await?;
    let (window, origin) = tree.find_window(scope).await?;
    let matches = tree.find_controls(&window, origin, scope, query).await?;
    if for_click && let [target] = matches.as_slice() {
        tree.check_click_descendants(
            &target.identity.node,
            target.control.bounds,
            scope,
            &target.control.role,
        )
        .await?;
    }
    Ok(matches)
}

async fn connect_bus(session: &Connection) -> LookupResult<Connection> {
    let address: String = call(session, BUS_NAME, BUS_PATH, BUS_NAME, "GetAddress", &())
        .await
        .map_err(|_| BUS_ERROR)?;
    let address: Address = address.parse().map_err(|_| BUS_ERROR)?;
    if !matches!(address.transport(), Transport::Unix(_)) {
        return Err(BUS_ERROR);
    }
    Builder::address(address)
        .map_err(|_| BUS_ERROR)?
        .build()
        .await
        .map_err(|_| BUS_ERROR)
}

async fn find_application(bus: &Connection, pid: u32) -> LookupResult<Option<String>> {
    let roots: Vec<ObjectRef> = call(
        bus,
        "org.a11y.atspi.Registry",
        ROOT,
        ACCESSIBLE,
        "GetChildren",
        &(),
    )
    .await
    .map_err(|_| BUS_ERROR)?;
    if roots.len() > MAX_APPLICATIONS {
        return Err("The accessibility registry exceeded its application limit.");
    }

    let mut application = None;
    for (name, path) in roots {
        if !name.starts_with(':') || path.as_str() != ROOT {
            continue;
        }
        let app_pid: u32 = match call(
            bus,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            &(name.as_str(),),
        )
        .await
        {
            Ok(app_pid) => app_pid,
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "org.freedesktop.DBus.Error.NameHasNoOwner" =>
            {
                continue;
            }
            Err(_) => return Err(BUS_ERROR),
        };
        if app_pid == pid {
            if application.as_ref().is_some_and(|known| known != &name) {
                return Err(SCOPE_ERROR);
            }
            application = Some(name);
        }
    }
    Ok(application)
}

struct Tree {
    bus: Connection,
    application: String,
}

#[derive(Clone, serde::Serialize, zbus::zvariant::Type)]
struct CollectionRule {
    states: Vec<i32>,
    state_match: i32,
    attributes: HashMap<String, String>,
    attribute_match: i32,
    roles: Vec<i32>,
    role_match: i32,
    interfaces: Vec<String>,
    interface_match: i32,
    invert: bool,
}

impl CollectionRule {
    fn for_control(role: Option<&str>) -> Self {
        Self::for_roles((0..=130).filter(|&index| {
            let states = if index == TABLE_CELL {
                1 << SELECTABLE
            } else {
                1 << EDITABLE
            };
            control_role(index, StateSet(states))
                .is_some_and(|mapped| role.is_none_or(|wanted| mapped == wanted))
        }))
    }

    fn for_roles(indices: impl IntoIterator<Item = u32>) -> Self {
        const MATCH_ALL: i32 = 1;
        const MATCH_ANY: i32 = 2;
        const MAX_MAPPED_ROLE: usize = 130;
        let mut roles = vec![0; MAX_MAPPED_ROLE / 32 + 1];
        for index in indices {
            roles[index as usize / 32] |= 1 << (index % 32);
        }
        Self {
            states: vec![(1 << VISIBLE) | (1 << SHOWING), 0],
            state_match: MATCH_ALL,
            attributes: HashMap::new(),
            attribute_match: MATCH_ALL,
            roles,
            role_match: MATCH_ANY,
            interfaces: Vec::new(),
            interface_match: MATCH_ALL,
            invert: false,
        }
    }
}

impl Tree {
    async fn connect(scope: &AccessibilityScope) -> LookupResult<Self> {
        let session = Connection::session().await.map_err(|_| BUS_ERROR)?;
        let bus = connect_bus(&session).await?;
        let Some(application) = find_application(&bus, scope.pid).await? else {
            // Some providers register even when the desktop-wide setting is off.
            // Consult it only when the focused app is missing from the registry.
            if desktop_enabled(&session).await == Ok(false) {
                return Err(DISABLED_ERROR);
            }
            return Err(APP_ERROR);
        };
        Ok(Self { bus, application })
    }

    fn matched_control(
        &self,
        window: &OwnedObjectPath,
        node: OwnedObjectPath,
        control: AccessibleControl,
    ) -> MatchedControl {
        MatchedControl {
            control,
            identity: ControlIdentity {
                application: self.application.clone(),
                window: window.clone(),
                node,
            },
        }
    }

    async fn find_window(
        &self,
        scope: &AccessibilityScope,
    ) -> LookupResult<(OwnedObjectPath, (i32, i32))> {
        self.find_window_matching(scope, is_window).await
    }

    async fn find_window_matching(
        &self,
        scope: &AccessibilityScope,
        matches_role: fn(u32) -> bool,
    ) -> LookupResult<(OwnedObjectPath, (i32, i32))> {
        let children = self.children(ROOT).await?;
        if children.len() > MAX_WINDOWS {
            return Err("The focused application exceeded the accessibility window limit.");
        }
        let mut matching = Vec::new();
        for child in children {
            let (role, states) = self.role_and_state(child.as_str()).await?;
            if !matches_role(role) || !states.is_showing() {
                continue;
            }
            let screen = self.extents(child.as_str(), SCREEN).await?;
            let Some(origins) = matching_window_origins(screen, scope) else {
                continue;
            };
            let local = self.extents(child.as_str(), WINDOW).await?;
            let origin = coordinate_origin(screen, local).ok_or(SCOPE_ERROR)?;
            if !origins.contains(&Some(origin)) {
                return Err(SCOPE_ERROR);
            }
            matching.push((child, origin, states.has(ACTIVE)));
        }
        if matching.len() == 1 {
            let (path, origin, _) = matching.pop().ok_or(SCOPE_ERROR)?;
            return Ok((path, origin));
        }
        // Maximized windows from one GTK process can have identical screen and
        // window coordinates. Require a unique exact title and a unique active
        // provider window to identify the same candidate; neither alone suffices.
        let title = scope.title.as_ref().ok_or(SCOPE_ERROR)?;
        if matching.iter().filter(|(_, _, active)| *active).count() != 1 {
            return Err(SCOPE_ERROR);
        }
        let mut resolved = None;
        for (path, origin, active) in matching {
            let name: String = self.property(path.as_str(), "Name").await?;
            if title.matches(&name) {
                if !active || resolved.is_some() {
                    return Err(SCOPE_ERROR);
                }
                resolved = Some((path, origin));
            }
        }
        resolved.ok_or(SCOPE_ERROR)
    }

    async fn find_controls(
        &self,
        window: &OwnedObjectPath,
        origin: (i32, i32),
        scope: &AccessibilityScope,
        query: &ControlQuery,
    ) -> LookupResult<Vec<MatchedControl>> {
        let wanted_name = query.name.trim().to_lowercase();
        if let Some(nodes) = self.collection_nodes(window, query.role.as_deref()).await? {
            // A provider's filtered Collection need not enumerate the contents of a plug
            // supplied by another process. Verify ownership of the scoped tree separately.
            let missing_icons = self.check_tree_ownership(window).await?;
            let candidates = stream::iter(nodes.into_iter().map(|node| {
                let wanted_name = &wanted_name;
                async move {
                    let (role, states) = self.role_and_state(node.as_str()).await?;
                    let candidate = self
                        .match_control(&node, role, states, scope, query, wanted_name)
                        .await?;
                    Ok::<_, &'static str>(
                        candidate.map(|(control, screen)| (node, control, screen)),
                    )
                }
            }))
            .buffered(16)
            .try_filter_map(|candidate| async { Ok(candidate) })
            .try_collect::<Vec<_>>()
            .await?;
            let mut matches = Vec::new();
            for (node, control, screen) in candidates {
                if let Some(parents) = self.visible_parents(window, &node).await? {
                    if control.role == "table_cell"
                        && !self.native_tree_table(window, &node, &parents).await?
                    {
                        continue;
                    }
                    self.verify_control(window, &node, &parents, screen, origin)
                        .await?;
                    if matches.len() == MAX_MATCHES {
                        return Err(
                            "The exact accessibility query exceeded its matching controls limit.",
                        );
                    }
                    matches.push(self.matched_control(window, node, control));
                }
            }
            return checked_matches(matches, missing_icons, query);
        }

        let mut matches = Vec::new();
        let mut missing_icons = false;
        let mut queue = VecDeque::from([(window.clone(), 0)]);
        let mut parents = HashMap::new();
        while let Some((node, depth)) = queue.pop_front() {
            if depth > 0 {
                let (role, states) = self.role_and_state(node.as_str()).await?;
                if !searchable_branch(role, states) {
                    missing_icons |= role == ICON && states.0 == 0;
                    continue;
                }
                if let Some((control, screen)) = self
                    .match_control(&node, role, states, scope, query, &wanted_name)
                    .await?
                {
                    if control.role == "table_cell"
                        && !self.native_tree_table(window, &node, &parents).await?
                    {
                        continue;
                    }
                    self.verify_control(window, &node, &parents, screen, origin)
                        .await?;
                    if matches.len() == MAX_MATCHES {
                        return Err(
                            "The exact accessibility query exceeded its matching controls limit.",
                        );
                    }
                    matches.push(self.matched_control(window, node.clone(), control));
                }
            }
            for child in self.children(node.as_str()).await? {
                if &child == window || parents.contains_key(&child) {
                    continue;
                }
                if parents.len() >= MAX_NODES || depth >= MAX_DEPTH {
                    return Err(
                        "The accessibility provider lacks collection support and exceeded the fallback traversal limit.",
                    );
                }
                parents.insert(child.clone(), node.clone());
                queue.push_back((child, depth + 1));
            }
        }
        checked_matches(matches, missing_icons, query)
    }

    async fn check_tree_ownership(&self, window: &OwnedObjectPath) -> LookupResult<bool> {
        // Collection can omit embedded providers. Check every child edge of eligible
        // ancestors, including passive containers. Offscreen documents and hidden
        // tabs cannot supply candidates through visible_parents.
        let mut current = vec![window.clone()];
        let mut missing_icons = false;
        let mut seen = HashSet::from([window.clone()]);
        for _ in 0..=MAX_OWNERSHIP_DEPTH {
            let mut batches = stream::iter(current.into_iter().map(|node| async move {
                if &node != window {
                    let (role, states) = self.role_and_state(node.as_str()).await?;
                    if !searchable_branch(role, states) {
                        return Ok::<_, &'static str>((Vec::new(), role == ICON && states.0 == 0));
                    }
                }
                Ok((self.children(node.as_str()).await?, false))
            }))
            .buffer_unordered(64);
            let mut next = Vec::new();
            while let Some((children, missing)) = batches.try_next().await? {
                missing_icons |= missing;
                for child in children {
                    if seen.insert(child.clone()) {
                        if seen.len() > MAX_OWNERSHIP_NODES {
                            return Err(
                                "The accessibility ownership check exceeded its node limit.",
                            );
                        }
                        next.push(child);
                    }
                }
            }
            if next.is_empty() {
                return Ok(missing_icons);
            }
            current = next;
        }
        Err("The accessibility ownership check exceeded its depth limit.")
    }

    async fn collection_nodes(
        &self,
        window: &OwnedObjectPath,
        role: Option<&str>,
    ) -> LookupResult<Option<Vec<OwnedObjectPath>>> {
        // Some browsers expose web documents in the window collection and
        // expose their contents only in each document's own collection.
        let mut pending = VecDeque::from([window.clone()]);
        let mut seen_documents = HashSet::new();
        let mut seen_controls = HashSet::new();
        let mut nodes = Vec::new();
        while let Some(root) = pending.pop_front() {
            let (controls, contents) = tokio::try_join!(
                self.collection_matches(&root, CollectionRule::for_control(role)),
                self.collection_matches(&root, CollectionRule::for_roles([DOCUMENT_WEB])),
            )?;
            let (Some(controls), Some(contents)) = (controls, contents) else {
                return Ok(None);
            };
            nodes.extend(
                controls
                    .into_iter()
                    .filter(|node| seen_controls.insert(node.clone())),
            );
            if nodes.len() + seen_documents.len() > MAX_COLLECTION_NODES as usize {
                return Err(
                    "The window and its accessible documents exceeded the collection node limit.",
                );
            }
            for document in contents {
                if !seen_documents.insert(document.clone()) {
                    continue;
                }
                if nodes.len() + seen_documents.len() > MAX_COLLECTION_NODES as usize {
                    return Err(
                        "The window and its accessible documents exceeded the collection node limit.",
                    );
                }
                let (role, states) = self.role_and_state(document.as_str()).await?;
                if role == DOCUMENT_WEB
                    && states.is_showing()
                    && self.visible_parents(window, &document).await?.is_some()
                {
                    self.prime_document_geometry(&document).await;
                    pending.push_back(document);
                }
            }
        }
        Ok(Some(nodes))
    }

    async fn collection_matches(
        &self,
        root: &OwnedObjectPath,
        rule: CollectionRule,
    ) -> LookupResult<Option<Vec<OwnedObjectPath>>> {
        const SORT_CANONICAL: u32 = 1;
        let result: zbus::Result<Vec<ObjectRef>> = call(
            &self.bus,
            &self.application,
            root.as_str(),
            COLLECTION,
            "GetMatches",
            &(rule, SORT_CANONICAL, MAX_COLLECTION_NODES + 1, true),
        )
        .await;
        let nodes = match result {
            Ok(nodes) => nodes,
            Err(zbus::Error::MethodError(name, _, _))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.UnknownMethod"
                        | "org.freedesktop.DBus.Error.UnknownInterface"
                        | "org.freedesktop.DBus.Error.NotSupported"
                ) =>
            {
                return Ok(None);
            }
            Err(_) => return Err(TREE_ERROR),
        };
        if nodes.len() > MAX_COLLECTION_NODES as usize {
            return Err("The accessible collection exceeded its per-query results limit.");
        }
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        for (name, path) in nodes {
            if path.as_str() == NULL {
                continue;
            }
            check_owner(&self.application, &name)?;
            if path != *root
                && path.as_str() != NULL
                && path.as_str() != ROOT
                && seen.insert(path.clone())
            {
                paths.push(path);
            }
        }
        Ok(Some(paths))
    }

    async fn match_control(
        &self,
        node: &OwnedObjectPath,
        role: u32,
        states: StateSet,
        scope: &AccessibilityScope,
        query: &ControlQuery,
        wanted_name: &str,
    ) -> LookupResult<Option<(AccessibleControl, Geometry)>> {
        let Some(role) = control_role(role, states) else {
            return Ok(None);
        };
        if !states.is_showing() || query.role.as_deref().is_some_and(|wanted| wanted != role) {
            return Ok(None);
        }
        let screen = self.extents(node.as_str(), SCREEN).await?;
        let Some(bounds) = shared_bounds(screen, scope) else {
            return Ok(None);
        };
        let name: String = self.property(node.as_str(), "Name").await?;
        let name = name.trim();
        if name.len() > MAX_NAME_BYTES || name.to_lowercase() != wanted_name {
            return Ok(None);
        }
        Ok(Some((
            AccessibleControl {
                name: name.to_owned(),
                role: role.to_owned(),
                state: states.control_state(),
                bounds,
            },
            screen,
        )))
    }

    async fn visible_parents(
        &self,
        window: &OwnedObjectPath,
        node: &OwnedObjectPath,
    ) -> LookupResult<Option<HashMap<OwnedObjectPath, OwnedObjectPath>>> {
        let mut route = HashMap::new();
        let mut current = node.clone();
        for _ in 0..MAX_DEPTH {
            let (name, parent): ObjectRef = self.property(current.as_str(), "Parent").await?;
            if name != self.application || parent.as_str() == NULL || parent.as_str() == ROOT {
                return Ok(None);
            }
            if parent == current || route.insert(current, parent.clone()).is_some() {
                return Err(TREE_ERROR);
            }
            if parent == *window {
                return Ok(Some(route));
            }
            let (role, states) = self.role_and_state(parent.as_str()).await?;
            if !searchable_branch(role, states) {
                return Ok(None);
            }
            current = parent;
        }
        Err("The accessible control exceeded its ancestor depth limit.")
    }

    // Selectable cells in native tree views represent rows such as file names.
    // Web and document tables can contain arbitrary document text or values.
    async fn native_tree_table(
        &self,
        window: &OwnedObjectPath,
        node: &OwnedObjectPath,
        parents: &HashMap<OwnedObjectPath, OwnedObjectPath>,
    ) -> LookupResult<bool> {
        let mut current = node;
        let mut table = false;
        while let Some(parent) = parents.get(current) {
            if parent == window {
                return Ok(table);
            }
            let (role, state) = self.role_and_state(parent.as_str()).await?;
            if !searchable_branch(role, state)
                || document_role(role)
                || role == 60
                || state.has(EDITABLE)
                || role == 79
            {
                return Ok(false);
            }
            table |= role == TREE_TABLE;
            current = parent;
        }
        Ok(false)
    }

    async fn verify_control(
        &self,
        window: &OwnedObjectPath,
        node: &OwnedObjectPath,
        parents: &HashMap<OwnedObjectPath, OwnedObjectPath>,
        screen: Geometry,
        origin: (i32, i32),
    ) -> LookupResult<()> {
        let local = self.extents(node.as_str(), WINDOW).await?;
        if coordinate_origin(screen, local) != Some(origin) {
            return Err(TREE_ERROR);
        }
        let mut center_hit = self.center_hits(window, node, parents, screen).await?;
        if center_hit.is_none() {
            // A cold remote document can temporarily return no hit at the point.
            tokio::time::sleep(COMPONENT_RETRY_DELAY).await;
            center_hit = self.center_hits(window, node, parents, screen).await?;
        }
        if center_hit != Some(true) {
            return Err("The matched control's visibility could not be verified.");
        }
        Ok(())
    }

    async fn center_hits(
        &self,
        window: &OwnedObjectPath,
        target: &OwnedObjectPath,
        parents: &HashMap<OwnedObjectPath, OwnedObjectPath>,
        screen: Geometry,
    ) -> LookupResult<Option<bool>> {
        let point = (
            screen.x + screen.width / 2,
            screen.y + screen.height / 2,
            SCREEN,
        );
        let mut route = Vec::new();
        let mut node = target;
        while let Some(parent) = parents.get(node) {
            route.push(parent);
            node = parent;
        }
        let mut current = window.clone();
        for _ in 0..MAX_DEPTH {
            let ((name, hit),): (ObjectRef,) = call(
                &self.bus,
                &self.application,
                current.as_str(),
                COMPONENT,
                "GetAccessibleAtPoint",
                &point,
            )
            .await
            .map_err(|_| TREE_ERROR)?;
            if hit.as_str() == NULL {
                // A GTK notebook with a single hidden tab cannot hit-test its
                // page strip. Resume inside its uniquely selected content only
                // when the already-verified ancestry and native geometry agree.
                if let Some(content) = self
                    .selected_notebook_content(&current, &route, point)
                    .await?
                {
                    current = content;
                    route.truncate(route.len() - 2);
                    continue;
                }
                return Ok(None);
            }
            if name != self.application || hit == current {
                return Ok(Some(false));
            }
            if &hit == target {
                return Ok(Some(true));
            }
            if let Some(position) = route.iter().position(|ancestor| *ancestor == &hit) {
                if position + 1 >= route.len() {
                    return Ok(Some(false));
                }
                route.truncate(position + 1);
                current = hit;
                continue;
            }

            // Some toolkits return the deepest object, such as a label inside a button.
            return self.hit_descends_from(hit, target, &route).await.map(Some);
        }
        Ok(Some(false))
    }

    async fn selected_notebook_content(
        &self,
        notebook: &OwnedObjectPath,
        route: &[&OwnedObjectPath],
        point: (i32, i32, u32),
    ) -> LookupResult<Option<OwnedObjectPath>> {
        let [.., content, page, last] = route else {
            return Ok(None);
        };
        if *last != notebook || self.role_and_state(notebook.as_str()).await?.0 != 38 {
            return Ok(None);
        }
        let (role, state) = self.role_and_state(page.as_str()).await?;
        if role != 37
            || !state.is_showing()
            || !state.has(SELECTED)
            || self.children(notebook.as_str()).await?.as_slice() != std::slice::from_ref(*page)
            || self.children(page.as_str()).await?.as_slice() != std::slice::from_ref(*content)
        {
            return Ok(None);
        }
        let tab = self.extents(page.as_str(), SCREEN).await?;
        if tab.width > 0 && tab.height > 0 {
            return Ok(None);
        }
        let ((owner, selected),): (ObjectRef,) = call(
            &self.bus,
            &self.application,
            notebook.as_str(),
            "org.a11y.atspi.Selection",
            "GetSelectedChild",
            &(0i32,),
        )
        .await
        .map_err(|_| TREE_ERROR)?;
        let area = self.extents(content.as_str(), SCREEN).await?;
        Ok((owner == self.application
            && selected == **page
            && self.role_and_state(content.as_str()).await?.1.is_showing()
            && covers_point(area, (i64::from(point.0), i64::from(point.1))))
        .then(|| (**content).clone()))
    }

    async fn hit_descends_from(
        &self,
        mut hit: OwnedObjectPath,
        target: &OwnedObjectPath,
        route: &[&OwnedObjectPath],
    ) -> LookupResult<bool> {
        for _ in 0..MAX_DEPTH {
            let (name, parent): ObjectRef = self.property(hit.as_str(), "Parent").await?;
            if name != self.application || parent.as_str() == NULL || parent == hit {
                return Ok(false);
            }
            if &parent == target {
                return Ok(true);
            }
            if route.contains(&&parent) || parent.as_str() == ROOT {
                return Ok(false);
            }
            hit = parent;
        }
        Ok(false)
    }

    // GetAccessibleAtPoint may stop at the link/card itself, or return its deepest
    // child. In both cases, a distinct action at the click point must veto activation.
    async fn check_click_descendants(
        &self,
        target: &OwnedObjectPath,
        bounds: Region,
        scope: &AccessibilityScope,
        target_role: &str,
    ) -> LookupResult<()> {
        let point = (
            i64::from(scope.monitor.x) + i64::from(bounds.x) + i64::from(bounds.width / 2),
            i64::from(scope.monitor.y) + i64::from(bounds.y) + i64::from(bounds.height / 2),
        );
        let mut pending = VecDeque::from([(target.clone(), 0)]);
        let mut seen = HashSet::from([target.clone()]);
        while let Some((parent, depth)) = pending.pop_front() {
            for node in self.children(parent.as_str()).await? {
                if !seen.insert(node.clone()) || seen.len() > MAX_NODES || depth >= MAX_DEPTH {
                    return Err(TREE_ERROR);
                }
                let (role, states) = self.role_and_state(node.as_str()).await?;
                if !states.is_showing() {
                    continue;
                }
                if target_role == "combo_box"
                    && depth == 0
                    && role == MENU
                    && self.hidden_select_popup(target, &node).await == Ok(true)
                {
                    continue;
                }
                let interfaces: Vec<String> = call(
                    &self.bus,
                    &self.application,
                    node.as_str(),
                    ACCESSIBLE,
                    "GetInterfaces",
                    &(),
                )
                .await
                .map_err(|_| TREE_ERROR)?;
                let has_actions = if interfaces.iter().any(|name| name == ACTION) {
                    let count: OwnedValue = call(
                        &self.bus,
                        &self.application,
                        node.as_str(),
                        PROPERTIES,
                        "Get",
                        &(ACTION, "NActions"),
                    )
                    .await
                    .map_err(|_| TREE_ERROR)?;
                    match i32::try_from(count).map_err(|_| TREE_ERROR)? {
                        0 => false,
                        1 if target_role == "link" && depth == 0 && role == SECTION => {
                            // Firefox reports the containing link's action on a passive section.
                            // Require the link itself to expose the jump action being delegated.
                            !self
                                .primary_action(&node)
                                .await
                                .is_ok_and(|name| name == "clickAncestor")
                                || !self
                                    .primary_action(target)
                                    .await
                                    .is_ok_and(|name| name == "jump")
                        }
                        _ => true,
                    }
                } else {
                    false
                };
                let value = interfaces.iter().any(|name| name == "org.a11y.atspi.Value");
                let independent = has_independent_action(role, states, has_actions, value);
                if independent {
                    let screen = self.extents(node.as_str(), SCREEN).await?;
                    if screen.width <= 0 || screen.height <= 0 || covers_point(screen, point) {
                        return Err(
                            "A nested control may receive the click. Use a screenshot or select it explicitly.",
                        );
                    }
                }
                pending.push_back((node, depth + 1));
            }
        }
        Ok(())
    }

    async fn hidden_select_popup(
        &self,
        target: &OwnedObjectPath,
        popup: &OwnedObjectPath,
    ) -> LookupResult<bool> {
        // Firefox exposes a closed HTML select's popup and current option as
        // showing. The native select itself owns the click while its popup is
        // unrendered. A visible menu or an independently actionable child
        // continues through the ordinary descendant checks.
        let mut retries = 0;
        loop {
            let (select, menu, action) = tokio::join!(
                self.attributes(target),
                self.attributes(popup),
                self.primary_action(target)
            );
            let (select, menu) = (select?, menu?);
            let action = action.unwrap_or_default();
            if (select.is_empty() || menu.is_empty() || action.is_empty()) && retries < 2 {
                // Firefox can return empty attributes and action names until
                // the requested remote-document cache domains are populated.
                retries += 1;
                tokio::time::sleep(COMPONENT_RETRY_DELAY).await;
                continue;
            }
            if select.get("tag").map(String::as_str) != Some("select")
                || menu.get("display").map(String::as_str) != Some("none")
                || menu.get("ispopup").map(String::as_str) != Some("auto")
                || action != "open"
            {
                return Ok(false);
            }
            break;
        }
        let (role, state) = self.role_and_state(target.as_str()).await?;
        if role != COMBO_BOX || !state.has(EXPANDABLE) || state.has(EXPANDED) {
            return Ok(false);
        }
        let rect = self.extents(popup.as_str(), SCREEN).await?;
        Ok(rect.width <= 0 && rect.height <= 0)
    }

    async fn attributes(&self, node: &OwnedObjectPath) -> LookupResult<HashMap<String, String>> {
        call(
            &self.bus,
            &self.application,
            node.as_str(),
            ACCESSIBLE,
            "GetAttributes",
            &(),
        )
        .await
        .map_err(|_| TREE_ERROR)
    }

    async fn primary_action(&self, node: &OwnedObjectPath) -> LookupResult<String> {
        call(
            &self.bus,
            &self.application,
            node.as_str(),
            ACTION,
            "GetName",
            &(0i32,),
        )
        .await
        .map_err(|_| TREE_ERROR)
    }

    async fn children(&self, path: &str) -> LookupResult<Vec<OwnedObjectPath>> {
        let children: Vec<ObjectRef> = call(
            &self.bus,
            &self.application,
            path,
            ACCESSIBLE,
            "GetChildren",
            &(),
        )
        .await
        .map_err(|_| TREE_ERROR)?;
        owned_children(&self.application, children)
    }

    async fn role_and_state(&self, path: &str) -> LookupResult<(u32, StateSet)> {
        let (role, states): (u32, Vec<u32>) = tokio::try_join!(
            call(
                &self.bus,
                &self.application,
                path,
                ACCESSIBLE,
                "GetRole",
                &()
            ),
            call(
                &self.bus,
                &self.application,
                path,
                ACCESSIBLE,
                "GetState",
                &()
            ),
        )
        .map_err(|_| TREE_ERROR)?;
        let [low, high] = states.as_slice() else {
            return Err(TREE_ERROR);
        };
        Ok((role, StateSet(u64::from(*low) | (u64::from(*high) << 32))))
    }

    // Remote providers can populate descendant geometry lazily. Request the
    // visible document's extents before walking it. This is only a hint. Each
    // control must still pass its own bounds, origin and hit checks.
    async fn prime_document_geometry(&self, document: &OwnedObjectPath) {
        let _ = self.extents(document.as_str(), SCREEN).await;
    }

    async fn extents(&self, path: &str, coordinates: u32) -> LookupResult<Geometry> {
        let ((x, y, width, height),): ((i32, i32, i32, i32),) = call(
            &self.bus,
            &self.application,
            path,
            COMPONENT,
            "GetExtents",
            &(coordinates,),
        )
        .await
        .map_err(|_| TREE_ERROR)?;
        Ok(Geometry {
            x,
            y,
            width,
            height,
        })
    }

    async fn property<T>(&self, path: &str, name: &str) -> LookupResult<T>
    where
        T: TryFrom<OwnedValue>,
    {
        let value: OwnedValue = call(
            &self.bus,
            &self.application,
            path,
            PROPERTIES,
            "Get",
            &(ACCESSIBLE, name),
        )
        .await
        .map_err(|_| TREE_ERROR)?;
        T::try_from(value).map_err(|_| TREE_ERROR)
    }
}

fn has_independent_action(role: u32, states: StateSet, has_actions: bool, value: bool) -> bool {
    states.has(FOCUSABLE)
        || states.has(EDITABLE)
        || has_actions
        || value
        || control_role(role, states).is_some_and(|name| name != "image")
}

fn covers_point(rect: Geometry, (x, y): (i64, i64)) -> bool {
    let left = i64::from(rect.x);
    let top = i64::from(rect.y);
    x >= left && y >= top && x < left + i64::from(rect.width) && y < top + i64::from(rect.height)
}

fn check_owner(application: &str, owner: &str) -> LookupResult<()> {
    if owner != application {
        return Err(INCOMPLETE_TREE);
    }
    Ok(())
}

fn owned_children(
    application: &str,
    children: Vec<ObjectRef>,
) -> LookupResult<Vec<OwnedObjectPath>> {
    let mut owned = Vec::new();
    for (owner, path) in children {
        if path.as_str() == NULL {
            continue;
        }
        check_owner(application, &owner)?;
        if path.as_str() != ROOT {
            owned.push(path);
        }
    }
    Ok(owned)
}

async fn call<B, R>(
    bus: &Connection,
    destination: &str,
    path: &str,
    interface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<R>
where
    B: serde::Serialize + DynamicType,
    R: for<'a> DynamicDeserialize<'a>,
{
    let reply = bus
        .call_method(Some(destination), path, Some(interface), method, body)
        .await?;
    let body = reply.body();
    if body.len() > MAX_REPLY_BYTES {
        return Err(zbus::Error::ExcessData);
    }
    body.deserialize()
}

#[derive(Clone, Copy)]
struct StateSet(u64);

impl StateSet {
    fn has(self, state: u32) -> bool {
        self.0 & (1 << state) != 0
    }

    fn is_showing(self) -> bool {
        self.has(VISIBLE)
            && self.has(SHOWING)
            && !self.has(DEFUNCT)
            && !self.has(ICONIFIED)
            && !self.has(STALE)
    }

    fn control_state(self) -> ControlState {
        // GTK 4 exposes sensitivity for enabled controls and may omit ENABLED.
        if self.has(SENSITIVE) {
            ControlState::Enabled
        } else if self.has(ENABLED) {
            ControlState::Unknown
        } else {
            ControlState::Disabled
        }
    }
}

fn is_window(role: u32) -> bool {
    matches!(role, 2 | 16 | 19 | 23 | 69)
}

fn checked_matches(
    matches: Vec<MatchedControl>,
    missing_icons: bool,
    query: &ControlQuery,
) -> LookupResult<Vec<MatchedControl>> {
    if matches.is_empty()
        && missing_icons
        && query.role.as_deref().is_none_or(|role| role == "icon")
    {
        return Err(ICON_GEOMETRY_GUIDANCE);
    }
    Ok(matches)
}

fn document_role(role: u32) -> bool {
    matches!(role, 82 | 92..=96)
}

fn searchable_branch(role: u32, states: StateSet) -> bool {
    states.is_showing() && role != PASSWORD_TEXT && !is_window(role)
}

fn control_role(role: u32, states: StateSet) -> Option<&'static str> {
    Some(match role {
        7 => "check_box",
        COMBO_BOX => "combo_box",
        ICON => "icon",
        27 => "image",
        35 | 8 | 45 | 59 => "menu_item",
        37 => "tab",
        43 | 129 => "button",
        44 => "radio_button",
        51 => "slider",
        52 => "spin_button",
        TABLE_CELL if states.has(SELECTABLE) && !states.has(EDITABLE) => "table_cell",
        61 if states.has(EDITABLE) => "text_field",
        62 => "toggle_button",
        79 => "text_field",
        88 => "link",
        130 => "switch",
        _ => return None,
    })
}

fn matching_window_origins(
    screen: Geometry,
    scope: &AccessibilityScope,
) -> Option<[Option<(i32, i32)>; 5]> {
    // GTK under a compositing, reparenting WM reports its visible decoration
    // rectangle, which excludes invisible resize handles and shadows. Require
    // exact published extents corroborated by the containing native frame.
    let decorated =
        scope.wm_frame == Some(screen) && scope.frame.is_some_and(|frame| frame.contains(screen));
    if screen != scope.window
        && scope.frame != Some(screen)
        && scope.content != Some(screen)
        && !decorated
    {
        return None;
    }
    // Firefox can use GTK's decoration origin for WINDOW coordinates even
    // when its SCREEN rectangle is the X11 client. It can also use screen
    // coordinates for both coordinate types.
    Some([
        Some((0, 0)),
        Some((scope.window.x, scope.window.y)),
        scope.frame.map(|frame| (frame.x, frame.y)),
        scope.wm_frame.map(|frame| (frame.x, frame.y)),
        scope.content.map(|content| (content.x, content.y)),
    ])
}

fn coordinate_origin(screen: Geometry, local: Geometry) -> Option<(i32, i32)> {
    if screen.width != local.width || screen.height != local.height {
        return None;
    }
    Some((
        screen.x.checked_sub(local.x)?,
        screen.y.checked_sub(local.y)?,
    ))
}

fn shared_bounds(rect: Geometry, scope: &AccessibilityScope) -> Option<Region> {
    if rect.width <= 0 || rect.height <= 0 {
        return None;
    }
    for area in [scope.monitor, scope.content.unwrap_or(scope.window)] {
        if rect.x < area.x
            || rect.y < area.y
            || rect.x.checked_add(rect.width)? > area.x.checked_add(area.width)?
            || rect.y.checked_add(rect.height)? > area.y.checked_add(area.height)?
        {
            return None;
        }
    }
    Some(Region {
        x: u32::try_from(i64::from(rect.x) - i64::from(scope.monitor.x)).ok()?,
        y: u32::try_from(i64::from(rect.y) - i64::from(scope.monitor.y)).ok()?,
        width: rect.width as u32,
        height: rect.height as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(x: i32, y: i32, width: i32, height: i32) -> Geometry {
        Geometry {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn central_action_is_distinct_from_a_passive_caption_or_icon() {
        let bounds = geometry(100, 40, 40, 20);
        assert!(covers_point(bounds, (120, 50)));
        assert!(!covers_point(bounds, (140, 50)));
        let showing = StateSet((1 << VISIBLE) | (1 << SHOWING));
        assert!(has_independent_action(43, showing, false, false)); // button
        assert!(!has_independent_action(29, showing, false, false)); // label
        assert!(!has_independent_action(27, showing, false, false)); // image
        assert!(has_independent_action(27, showing, true, false));
        assert!(has_independent_action(
            29,
            StateSet(1 << FOCUSABLE),
            false,
            false
        ));
    }

    #[test]
    fn a_foreign_subtree_cannot_be_silently_counted_as_absent() {
        let path = |p| OwnedObjectPath::try_from(p).unwrap();
        let host = (":1.100".to_owned(), path("/host_save"));
        let other = (":1.101".to_owned(), path("/embedded_save"));
        assert!(owned_children(":1.100", vec![host.clone()]).is_ok());
        assert_eq!(
            owned_children(":1.100", vec![other.clone()]).unwrap_err(),
            INCOMPLETE_TREE
        );
        assert_eq!(
            owned_children(":1.100", vec![host, other]).unwrap_err(),
            INCOMPLETE_TREE
        );
    }

    #[test]
    fn matches_require_native_coordinates_and_shared_bounds() {
        let scope = AccessibilityScope {
            xid: 1,
            focus: 1,
            pid: 1,
            monitor: geometry(-100, -60, 100, 60),
            window: geometry(-95, -55, 60, 50),
            content: None,
            frame: None,
            title: None,
            wm_frame: None,
        };
        let screen = geometry(-70, -40, 20, 10);
        assert_eq!(
            coordinate_origin(screen, geometry(25, 15, 20, 10)),
            Some((-95, -55))
        );
        assert_eq!(coordinate_origin(screen, geometry(25, 15, 21, 10)), None);
        let region = shared_bounds(screen, &scope).unwrap();
        assert_eq!(
            (region.x, region.y, region.width, region.height),
            (30, 20, 20, 10)
        );
        assert!(shared_bounds(geometry(-36, -8, 2, 1), &scope).is_none());
        assert!(
            shared_bounds(
                geometry(-41, -20, 10, 10),
                &AccessibilityScope {
                    monitor: geometry(-100, -60, 60, 60),
                    ..scope
                },
            )
            .is_none()
        );
    }

    #[test]
    fn windowed_firefox_uses_the_decoration_origin_for_window_extents() {
        let scope = AccessibilityScope {
            xid: 1,
            focus: 1,
            pid: 1,
            monitor: geometry(0, 0, 1920, 1080),
            window: geometry(50, 32, 1280, 1040),
            content: None,
            frame: None,
            title: None,
            wm_frame: Some(geometry(50, 0, 1280, 1072)),
        };
        let origins = matching_window_origins(scope.window, &scope).unwrap();
        let origin = coordinate_origin(scope.window, geometry(0, 32, 1280, 1040));
        assert_eq!(origin, Some((50, 0)));
        assert!(origins.contains(&origin));
        assert!(!origins.contains(&Some((49, 0))));
        assert!(matching_window_origins(geometry(50, 0, 1280, 1072), &scope).is_none());

        let control = geometry(275, 32, 36, 44);
        assert_eq!(
            coordinate_origin(control, geometry(225, 32, 36, 44)),
            origin
        );
        assert_ne!(
            coordinate_origin(control, geometry(225, 31, 36, 44)),
            origin
        );
    }

    #[test]
    fn gtk_window_with_shadow_matches_its_visible_decorations() {
        let client = geometry(151, 87, 360, 250);
        let decorated = geometry(151, 50, 360, 287);
        let scope = AccessibilityScope {
            xid: 1,
            focus: 1,
            pid: 1,
            monitor: geometry(0, 0, 1024, 768),
            window: client,
            frame: Some(geometry(141, 42, 380, 305)),
            wm_frame: Some(decorated),
            content: None,
            title: None,
        };
        let origins = matching_window_origins(decorated, &scope).unwrap();
        assert!(origins.contains(&coordinate_origin(decorated, geometry(0, -37, 360, 287))));
        assert!(matching_window_origins(geometry(152, 50, 360, 287), &scope).is_none());
        assert!(
            matching_window_origins(
                decorated,
                &AccessibilityScope {
                    frame: None,
                    ..scope
                }
            )
            .is_none()
        );
    }

    #[test]
    fn client_decorations_allow_the_exact_content_drawable() {
        let content = geometry(5, 5, 800, 600);
        let scope = AccessibilityScope {
            xid: 1,
            focus: 1,
            pid: 1,
            monitor: geometry(0, 0, 810, 610),
            window: geometry(0, 0, 810, 610),
            content: Some(content),
            frame: None,
            title: None,
            wm_frame: None,
        };
        let allowed = matching_window_origins(content, &scope).unwrap();
        assert!(allowed.contains(&Some((5, 5))));
        assert!(allowed.contains(&Some((0, 0))));
        assert!(matching_window_origins(geometry(4, 5, 800, 600), &scope).is_none());
        assert!(shared_bounds(geometry(5, 5, 10, 10), &scope).is_some());
        assert!(shared_bounds(geometry(4, 5, 10, 10), &scope).is_none());
    }

    #[test]
    fn atspi_struct_results_keep_their_dbus_signature() {
        use zbus::Message;

        assert_eq!(
            <CollectionRule as zbus::zvariant::Type>::SIGNATURE.to_string(),
            "(aiia{ss}iaiiasib)"
        );
        let request = Message::method_call(ROOT, "GetExtents")
            .unwrap()
            .build(&(SCREEN,))
            .unwrap();
        let body = ((-8i32, 3i32, 10i32, 13i32),);
        let response = Message::method_return(&request.header())
            .unwrap()
            .build(&body)
            .unwrap();
        let extents: ((i32, i32, i32, i32),) = response.body().deserialize().unwrap();
        assert_eq!(extents, body);

        let reference = (":1.23".to_owned(), OwnedObjectPath::try_from(ROOT).unwrap());
        let response = Message::method_return(&request.header())
            .unwrap()
            .build(&(reference.clone(),))
            .unwrap();
        let hit: (ObjectRef,) = response.body().deserialize().unwrap();
        assert_eq!(hit.0, reference);
    }

    #[test]
    fn protected_and_noneditable_text_roles_do_not_match() {
        let showing = StateSet((1 << VISIBLE) | (1 << SHOWING) | (1 << SENSITIVE));
        assert!(showing.is_showing());
        assert!(matches!(showing.control_state(), ControlState::Enabled));
        assert!(matches!(
            StateSet(showing.0 & !(1 << SENSITIVE)).control_state(),
            ControlState::Disabled
        ));
        assert!(!StateSet(showing.0 | (1 << STALE)).is_showing());
        assert_eq!(control_role(PASSWORD_TEXT, showing), None);
        assert_eq!(control_role(61, showing), None);
        assert_eq!(
            control_role(61, StateSet(showing.0 | (1 << EDITABLE))),
            Some("text_field")
        );
    }

    #[tokio::test]
    #[ignore = "requires Xvfb, a private session bus and runtime directory, and GTK 3"]
    async fn atspi_reads_only_visible_named_controls_on_virtual_display() -> anyhow::Result<()> {
        use std::{path::PathBuf, process::Stdio};

        use anyhow::{Context as _, ensure};
        use tokio::{
            io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
            process::Command,
        };
        use x11rb_async::{
            connection::Connection as _,
            protocol::xproto::{self, ConnectionExt as _},
            rust_connection::RustConnection,
        };

        ensure!(
            std::env::var("DESKTOP_MCP_XVFB_DISPLAY")
                .ok()
                .is_some_and(|name| std::env::var("DISPLAY").as_deref() == Ok(&name)),
            "Run under dbus-run-session and Xvfb, and set DESKTOP_MCP_XVFB_DISPLAY to its DISPLAY"
        );
        // A private session bus can still put its AT-SPI socket in the live
        // desktop's runtime directory. Give this test its own socket path.
        let temporary = std::env::temp_dir();
        ensure!(
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .is_some_and(|path| path != temporary && path.starts_with(&temporary)),
            "Set XDG_RUNTIME_DIR to a private temporary directory before starting dbus-run-session"
        );
        let mut fixture = Command::new("/usr/bin/python3")
            .args([
                "-I",
                "-c",
                r#"
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
gi.require_version("Atk", "1.0")
from gi.repository import Atk, GdkX11, GLib, Gtk
import os
import sys

window = Gtk.Window(title="Accessibility fixture")
window.set_default_size(320, 200)
window.move(70, 50)
layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
window.add(layout)
for label, enabled in [("Export", True), ("Save", True), ("Save", False), ("Hidden", True)]:
    button = Gtk.Button(label=label)
    button.set_sensitive(enabled)
    layout.pack_start(button, True, True, 2)
for test_name, child in [("Photo with caption", Gtk.Label(label="Caption")),
                         ("Photo with star", Gtk.Button(label="Star"))]:
    card = Gtk.EventBox()
    card.get_accessible().set_role(Atk.Role.LINK)
    card.get_accessible().set_name(test_name)
    card.add(child)
    layout.pack_start(card, True, True, 0)
rows = []
for title in ("Work", "Personal"):
    row = Gtk.Box()
    row.get_accessible().set_role(Atk.Role.PANEL)
    row.get_accessible().set_name(title)
    row.pack_start(Gtk.Button(label="Remove"), True, True, 0)
    layout.pack_start(row, True, True, 0)
    rows.append(row)
if os.environ.get("MAGIC_CONCH_TEST_SCOPED_OCR"):
    row = Gtk.Box()
    row.get_accessible().set_role(Atk.Role.PANEL)
    row.get_accessible().set_name("Visual controls")
    visual = Gtk.Button()
    label = Gtk.Label()
    label.set_markup('<span size="large" weight="bold">REVIEW</span>')
    visual.add(label)
    visual.get_accessible().set_name("")
    row.pack_start(visual, True, True, 0)
    layout.pack_start(row, True, True, 0)
checkbox = Gtk.CheckButton(label="Share updates")
layout.pack_start(checkbox, True, True, 0)
email = Gtk.Entry()
email.get_accessible().set_name("Contact email")
email.set_text("editable-value-must-remain-private")
layout.pack_start(email, True, True, 0)
status = Gtk.Statusbar()
status.push(status.get_context_id("fixture"), "Saved")
status.get_accessible().set_name("Saved")
layout.pack_start(status, False, False, 0)
status_group = Gtk.Box()
status_group.get_accessible().set_role(Atk.Role.STATUSBAR)
status_group.get_accessible().set_name("Synchronization")
status_group.pack_start(Gtk.Label(label="Sync complete"), True, True, 0)
layout.pack_start(status_group, False, False, 0)
layout.pack_start(Gtk.Label(label="Private sidebar label"), False, False, 0)
password = Gtk.Entry()
password.set_visibility(False)
password.get_accessible().set_name("protected-field-must-remain-private")
layout.pack_start(password, True, True, 0)
def change_state(fd, condition):
    command = sys.stdin.readline().strip()
    if command == "many":
        fixed = Gtk.Fixed()
        for index in range(320):
            fixed.put(Gtk.Label(label="Private passive body"), index % 20, index % 10)
        layout.pack_start(fixed, False, False, 0)
        fixed.show_all()
    elif command == "recycle":
        rows[0].get_accessible().set_name("Personal")
    elif command == "unresolved":
        window.get_accessible().set_role(Atk.Role.PANEL)
    elif command == "focus":
        email.grab_focus()
    else:
        checkbox.set_inconsistent(command == "mixed")
        checkbox.set_active(command == "on")
    print("changed", flush=True)
    return True
GLib.io_add_watch(sys.stdin, GLib.IO_IN, change_state)
window.show_all()
button.hide()
print(window.get_window().get_xid(), flush=True)
Gtk.main()
"#,
            ])
            .env("GDK_BACKEND", "x11")
            .env("NO_AT_BRIDGE", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut fixture_output = BufReader::new(fixture.stdout.take().unwrap()).lines();
        let xid: u32 = tokio::time::timeout(Duration::from_secs(5), fixture_output.next_line())
            .await??
            .context("GTK fixture exited before creating its window")?
            .parse()?;

        // Xvfb has no window manager to advertise a focused client.
        let (x11, screen, drive) = RustConnection::connect(None).await?;
        let _drive = tokio::spawn(drive);
        let root = &x11.setup().roots[screen];
        let monitor = geometry(
            0,
            0,
            i32::from(root.width_in_pixels),
            i32::from(root.height_in_pixels),
        );
        let active_window = x11
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .await?
            .reply()
            .await?
            .atom;
        x11.change_property(
            xproto::PropMode::REPLACE,
            root.root,
            active_window,
            xproto::AtomEnum::WINDOW,
            32,
            1,
            &xid.to_ne_bytes(),
        )
        .await?
        .check()
        .await?;
        let frame_extents = x11
            .intern_atom(false, b"_NET_FRAME_EXTENTS")
            .await?
            .reply()
            .await?
            .atom;
        x11.change_property(
            xproto::PropMode::REPLACE,
            xid,
            frame_extents,
            xproto::AtomEnum::CARDINAL,
            32,
            4,
            [0u32, 0, 32, 0].map(u32::to_ne_bytes).as_flattened(),
        )
        .await?
        .check()
        .await?;
        x11.set_input_focus(xproto::InputFocus::PARENT, xid, 0u32)
            .await?
            .check()
            .await?;

        let sharing = std::sync::Arc::new(crate::x11::Sharing::open_virtual(monitor, false).await?);
        let scope = sharing.accessibility_scope().await?;
        assert_eq!(scope.xid, xid);
        assert_eq!(
            scope.wm_frame.map(|frame| (frame.x, frame.y)),
            Some((scope.window.x, scope.window.y - 32))
        );
        let query = |name: &str| ControlQuery {
            name: name.to_owned(),
            role: Some("button".to_owned()),
        };
        let mut found = Vec::new();
        for _ in 0..20 {
            if let Ok(matches) = lookup(&scope, &query(" export "), false).await
                && !matches.is_empty()
            {
                found = matches;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if found.is_empty() {
            found = lookup(&scope, &query(" export "), false)
                .await
                .map_err(anyhow::Error::msg)?;
        }
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].control.name, "Export");
        assert!(matches!(found[0].control.state, ControlState::Enabled));
        sharing
            .recheck_accessibility_scope(&scope, &[found[0].control.bounds])
            .await?;

        let overview = inspect(&sharing, None, None, false, false)
            .await
            .map_err(anyhow::Error::msg)?;
        let exported =
            serde_json::to_string(&overview.nodes.iter().map(|n| &n.fields).collect::<Vec<_>>())?;
        assert!(!exported.contains("must-remain-private") && !exported.contains("Hidden"));
        assert!(!exported.contains("Saved"));
        if std::env::var_os("MAGIC_CONCH_TEST_SCOPED_OCR").is_some() {
            use crate::{
                desktop::{Controller, Session, perception},
                input::InputPace,
                observation::WindowInspection,
            };
            use serde_json::json;

            let controller = Controller::new();
            let lease = controller
                .begin(InputPace::Immediate)
                .context("start the fixture grant")?;
            let session = Session::X11(sharing.clone());
            controller.publish_sharing(lease.generation, Session::X11(sharing.clone()), "fixture");
            let inspected = controller
                .inspect_window(
                    &session,
                    &lease.session_id,
                    WindowInspection {
                        session_id: None,
                        query: None,
                        within_ref: None,
                        match_status: false,
                        document_only: false,
                    },
                    None,
                )
                .await;
            let nodes = inspected
                .structured_content
                .as_ref()
                .and_then(|v| v["nodes"].as_array())
                .context("inspect groups")?;
            let group = |name| {
                nodes
                    .iter()
                    .find(|node| node["name"] == name)
                    .context("find the test group")
            };
            let result = controller
                .suggest_control(
                    &session,
                    serde_json::from_value(json!({
                        "session_id":lease.session_id,"within_ref":group("Visual controls")?["ref"],
                        "role":"button","task":"Find the Review button","visible_label":"REVIEW"
                    }))?,
                )
                .await?;
            let fields = result.structured_content.context("no OCR advice")?;
            assert_eq!(fields["label_evidence"]["status"], "one_hint", "{fields}");
            assert_eq!(fields["label_evidence"]["ocr_attempted"], true);
            assert!(fields["candidates"][0]["name"].is_null());
            assert_eq!(fields["eligible_for_input"], false);
            assert!(controller.state.lock().unwrap().last_screenshot.is_none());
            if perception::laya_available() {
                let result = controller.suggest_control(&session, serde_json::from_value(json!({
                    "session_id":lease.session_id,"within_ref":group("Work")?["ref"],
                    "role":"button","task":"Use Remove in the Work row","verify_with_laya":true,
                }))?).await?;
                let fields = result.structured_content.context("no Laya preview")?;
                assert!(
                    matches!(
                        fields["model_status"].as_str(),
                        Some("corroborated" | "abstained" | "order_dependent")
                    ),
                    "{fields}"
                );
                assert_eq!(fields["eligible_for_input"], false);
            }
        }
        for (query, expected) in [
            ("sAvEd", Some("Saved")),
            ("sync complete", Some("Sync complete")),
            ("Save", None),
            ("Private sidebar label", None),
            ("editable-value-must-remain-private", None),
            ("protected-field-must-remain-private", None),
        ] {
            let inspection = inspect(&sharing, Some(query), None, false, true)
                .await
                .map_err(anyhow::Error::msg)?;
            assert_eq!(
                inspection.status_match.as_deref(),
                expected,
                "query {query}"
            );
            assert!(inspection.nodes.is_empty());
        }
        let export = found[0].control.bounds;
        let overlay = x11.generate_id().await?;
        x11.create_window(
            0,
            overlay,
            root.root,
            i16::try_from(export.x)?,
            i16::try_from(export.y)?,
            u16::try_from(export.width)?,
            u16::try_from(export.height)?,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            0,
            &xproto::CreateWindowAux::new().background_pixel(root.black_pixel),
        )
        .await?
        .check()
        .await?;
        x11.map_window(overlay).await?.check().await?;
        let covered = inspect(&sharing, None, None, false, false)
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(
            covered
                .nodes
                .iter()
                .all(|node| node.fields["name"] != "Export")
        );
        assert!(
            covered
                .nodes
                .iter()
                .any(|node| node.fields["name"] == "Save")
        );
        x11.destroy_window(overlay).await?.check().await?;

        let removes = inspect(&sharing, Some("mOv"), None, false, false)
            .await
            .map_err(anyhow::Error::msg)?;
        let remove_in = |row: &str| {
            removes.nodes.iter().find(|node| {
                node.fields["name"] == "Remove"
                    && node
                        .parent
                        .is_some_and(|i| removes.nodes[i].fields["name"] == row)
            })
        };
        let work = &remove_in("Work")
            .context("Missing Work row button")?
            .identity;
        assert!(remove_in("Personal").is_some());
        resolve_element(&sharing, work, true)
            .await
            .map_err(anyhow::Error::msg)?;
        let checkbox = &overview
            .nodes
            .iter()
            .find(|n| n.fields["name"] == "Share updates")
            .context("Missing checkbox")?
            .identity;
        let email = &overview
            .nodes
            .iter()
            .find(|n| n.fields["name"] == "Contact email")
            .context("Missing text field")?
            .identity;
        let mut fixture_input = fixture.stdin.take().context("missing GTK fixture input")?;
        for (command, expected) in [
            ("off", serde_json::json!(false)),
            ("on", serde_json::json!(true)),
            ("mixed", serde_json::json!("mixed")),
        ] {
            fixture_input
                .write_all(format!("{command}\n").as_bytes())
                .await?;
            assert_eq!(
                fixture_output.next_line().await?.as_deref(),
                Some("changed")
            );
            let current = inspect(&sharing, None, Some(checkbox), false, false)
                .await
                .map_err(anyhow::Error::msg)?;
            assert_eq!(current.nodes.len(), 1);
            assert_eq!(current.nodes[0].fields["checked"], expected);
        }
        fixture_input.write_all(b"focus\n").await?;
        assert_eq!(
            fixture_output.next_line().await?.as_deref(),
            Some("changed")
        );
        let field = resolve_element(&sharing, email, false)
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(field.editable && field.fields["focused"] == true);
        fixture_input.write_all(b"recycle\n").await?;
        assert_eq!(
            fixture_output.next_line().await?.as_deref(),
            Some("changed")
        );
        assert!(resolve_element(&sharing, work, true).await.is_err());

        let saves = lookup(&scope, &query("Save"), false)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(saves.len(), 2);
        assert!(
            saves
                .iter()
                .any(|control| matches!(control.control.state, ControlState::Disabled))
        );
        assert!(
            lookup(&scope, &query("Hidden"), false)
                .await
                .map_err(anyhow::Error::msg)?
                .is_empty()
        );
        let card = |name: &str| ControlQuery {
            name: name.to_owned(),
            role: Some("link".into()),
        };
        let passive = lookup(&scope, &card("Photo with caption"), true)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(passive.len(), 1);
        assert_eq!(
            lookup(&scope, &card("Photo with star"), false)
                .await
                .map_err(anyhow::Error::msg)?
                .len(),
            1
        );
        assert!(
            lookup(&scope, &card("Photo with star"), true)
                .await
                .is_err_and(|err| err.contains("nested control"))
        );
        fixture_input.write_all(b"many\n").await?;
        assert_eq!(
            fixture_output.next_line().await?.as_deref(),
            Some("changed")
        );
        let bounded = inspect(&sharing, Some("absent-needle"), None, false, false)
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(bounded.nodes.is_empty());
        assert!(
            bounded.partial_reason.is_some(),
            "An incomplete traversal cannot prove absence"
        );
        assert_eq!(
            focused_readiness(&sharing, false).await,
            Readiness::ProviderRegistered
        );
        fixture_input.write_all(b"unresolved\n").await?;
        assert_eq!(
            fixture_output.next_line().await?.as_deref(),
            Some("changed")
        );
        assert_eq!(
            focused_readiness(&sharing, false).await,
            Readiness::WindowUnresolved
        );
        fixture.kill().await?;
        Ok(())
    }
}
