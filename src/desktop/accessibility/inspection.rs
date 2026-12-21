use std::{collections::BTreeMap, sync::Arc};

use super::*;
use crate::x11::Sharing;
use serde_json::{Value as Json, json};
use tokio::time::{Instant, timeout, timeout_at};

const MAX_RESULTS: usize = 48;
const MAX_DOCUMENT_NODES: usize = 4096;
const MAX_DOCUMENT_QUEUE: usize = 1024;
const MAX_LABEL: usize = 240;
const SCAN_CONCURRENCY: usize = 8;
const PRIORITY_LOOKUP_TIME: Duration = Duration::from_millis(80);
const SCAN_TIME: Duration = Duration::from_millis(1000);
const INSPECT_TIME: Duration = Duration::from_millis(2200);
const STALE_REF: &str = "The referenced element or its window changed. Inspect the window again.";

const CHECKED: u32 = 4;
const COLLAPSED: u32 = 5;
const FOCUSED: u32 = 12;
const SELECTED: u32 = 23;
const INDETERMINATE: u32 = 32;
const CHECKABLE: u32 = 41;
const READ_ONLY: u32 = 43;

// Retain the original bus connection. A provider restart cannot reuse its unique
// name on that connection, including after the accessibility bus itself restarts.
#[derive(Clone)]
pub(in crate::desktop) struct ElementRef {
    tree: Arc<Tree>,
    xid: u32,
    pid: u32,
    window: OwnedObjectPath,
    ancestors: Vec<Ancestor>,
    node: OwnedObjectPath,
    role: u32,
    name: String,
}

impl ElementRef {
    pub(in crate::desktop) fn same_element(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.tree, &other.tree)
            && self.xid == other.xid
            && self.pid == other.pid
            && self.window == other.window
            && self.node == other.node
            && self.role == other.role
            && self.name == other.name
            && self.ancestors == other.ancestors
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Ancestor {
    path: OwnedObjectPath,
    role: u32,
    group_name: Option<String>,
}

pub(in crate::desktop) struct Inspection {
    pub(in crate::desktop) focus: Option<crate::input::KeyboardFocus>,
    pub(in crate::desktop) status_match: Option<String>,
    pub(in crate::desktop) nodes: Vec<InspectedNode>,
    pub(in crate::desktop) partial_reason: Option<&'static str>,
    pub(in crate::desktop) traversal: Option<(usize, usize)>,
}

pub(in crate::desktop) struct InspectedNode {
    pub(in crate::desktop) identity: ElementRef,
    pub(in crate::desktop) parent: Option<usize>,
    pub(in crate::desktop) editable: bool,
    pub(in crate::desktop) fields: Json,
    pub(in crate::desktop) bounds: Region,
}

pub(in crate::desktop) struct ResolvedElement {
    pub(in crate::desktop) scope: AccessibilityScope,
    pub(in crate::desktop) matched: MatchedControl,
    pub(in crate::desktop) fields: Json,
    pub(in crate::desktop) editable: bool,
}

struct Window {
    tree: Arc<Tree>,
    scope: AccessibilityScope,
    visible: Vec<Geometry>,
    path: OwnedObjectPath,
    origin: (i32, i32),
}

impl Window {
    async fn open(
        sharing: &Sharing,
        reference: Option<&ElementRef>,
        expected: Option<&AccessibilityScope>,
    ) -> LookupResult<Self> {
        let (scope, visible) = sharing
            .accessibility_visible_regions()
            .await
            .map_err(|_| SCOPE_ERROR)?;
        if expected.is_some_and(|original| original != &scope) {
            return Err(STALE_REF);
        }
        let tree = if let Some(reference) = reference {
            if reference.xid != scope.xid || reference.pid != scope.pid {
                return Err(STALE_REF);
            }
            reference.tree.clone()
        } else {
            Arc::new(Tree::connect(&scope).await?)
        };
        let (path, origin) = tree.find_window(&scope).await?;
        if reference.is_some_and(|reference| reference.window != path) {
            return Err(STALE_REF);
        }
        Ok(Self {
            tree,
            scope,
            visible,
            path,
            origin,
        })
    }

    async fn verify_bounds(
        &self,
        path: &OwnedObjectPath,
        lineage: &[Ancestor],
    ) -> LookupResult<Region> {
        let screen = self.tree.extents(path.as_str(), SCREEN).await?;
        let bounds = shared_bounds(screen, &self.scope).ok_or(SCOPE_ERROR)?;
        if !self.scope.contains_visible(&self.visible, bounds) {
            return Err(SCOPE_ERROR);
        }
        let mut parents = HashMap::new();
        let mut child = path;
        for ancestor in lineage.iter().rev() {
            parents.insert(child.clone(), ancestor.path.clone());
            child = &ancestor.path;
        }
        parents.insert(child.clone(), self.path.clone());
        self.tree
            .verify_control(&self.path, path, &parents, screen, self.origin)
            .await?;
        Ok(bounds)
    }

    async fn check_parent(
        &self,
        node: &OwnedObjectPath,
        parent: &OwnedObjectPath,
    ) -> LookupResult<()> {
        let (owner, actual): ObjectRef = self.tree.property(node.as_str(), "Parent").await?;
        if actual != *parent || owner != self.tree.application {
            return Err(STALE_REF);
        }
        Ok(())
    }

    async fn label(&self, path: &OwnedObjectPath) -> LookupResult<String> {
        // Never read Text, Value, Description, or document content.
        let name: String = self.tree.property(path.as_str(), "Name").await?;
        let name = name.trim();
        if name.len() > MAX_LABEL || name.chars().any(char::is_control) {
            return Err(TREE_ERROR);
        }
        Ok(name.to_owned())
    }
}

fn group_role(role: u32) -> Option<&'static str> {
    match role {
        32 | 90 | 91 => Some("row"),
        31 | 38 | 39 | 63 | 87 | 98 | 99 | 110 => Some("group"),
        _ => None,
    }
}

fn fields(role: u32, kind: &str, name: &str, state: StateSet) -> Json {
    let mut result = json!({"role":kind});
    if !name.is_empty() {
        result["name"] = json!(name);
    }
    if group_role(role).is_none() {
        result["enabled"] = match state.control_state() {
            ControlState::Enabled => json!(true),
            ControlState::Disabled => json!(false),
            ControlState::Unknown => Json::Null,
        };
    }
    if matches!(role, 7 | 8 | 44 | 45 | 62 | 130) || state.has(CHECKABLE) {
        result["checked"] = if state.has(INDETERMINATE) {
            json!("mixed")
        } else if state.has(CHECKED) {
            json!(true)
        } else if state.has(CHECKABLE) || matches!(role, 7 | 8 | 44 | 45 | 130) {
            // A successful AT-SPI GetState returns the entire bit set.
            json!(false)
        } else {
            Json::Null
        };
    }
    if state.has(SELECTABLE) || state.has(SELECTED) || role == 37 {
        result["selected"] = if state.has(SELECTED) {
            json!(true)
        } else if state.has(SELECTABLE) {
            json!(false)
        } else {
            Json::Null
        };
    }
    if state.has(FOCUSABLE) || state.has(FOCUSED) || kind == "text_field" {
        result["focused"] = if state.has(FOCUSED) {
            json!(true)
        } else if state.has(FOCUSABLE) {
            json!(false)
        } else {
            Json::Null
        };
    }
    if state.has(EXPANDABLE) || state.has(EXPANDED) || state.has(COLLAPSED) {
        result["expanded"] = json!(state.has(EXPANDED));
    }
    result
}

impl Window {
    // GTK exposes both its native Save As dialog and the embedded file picker
    // with the file-chooser role. Window-layer choosers remain boundaries.
    async fn embedded_file_chooser(
        &self,
        path: &OwnedObjectPath,
        lineage: &[Ancestor],
        role: u32,
        state: StateSet,
    ) -> LookupResult<Option<Region>> {
        const FILE_CHOOSER: u32 = 19;
        const WIDGET_LAYER: u32 = 3;
        if role != FILE_CHOOSER || !state.is_showing() {
            return Ok(None);
        }
        let (window_role, _) = self.tree.role_and_state(self.path.as_str()).await?;
        if window_role != FILE_CHOOSER {
            return Ok(None);
        }
        let layer: u32 = call(
            &self.tree.bus,
            &self.tree.application,
            path.as_str(),
            COMPONENT,
            "GetLayer",
            &(),
        )
        .await
        .map_err(|_| TREE_ERROR)?;
        if layer != WIDGET_LAYER {
            return Ok(None);
        }
        self.verify_bounds(path, lineage).await.map(Some)
    }

    async fn resolve(
        &self,
        reference: &ElementRef,
    ) -> LookupResult<(ResolvedElement, Vec<Region>)> {
        let mut parent = &self.path;
        let mut bounds = Vec::new();
        for (index, ancestor) in reference.ancestors.iter().enumerate() {
            self.check_parent(&ancestor.path, parent).await?;
            let (role, state) = self.tree.role_and_state(ancestor.path.as_str()).await?;
            if !searchable_branch(role, state) {
                let embedded = self
                    .embedded_file_chooser(
                        &ancestor.path,
                        &reference.ancestors[..index],
                        role,
                        state,
                    )
                    .await?
                    .ok_or(STALE_REF)?;
                bounds.push(embedded);
            }
            if role != ancestor.role || state.has(EDITABLE) || role == 79 {
                return Err(STALE_REF);
            }
            if group_role(role).is_some() {
                let name = self.label(&ancestor.path).await?;
                if ancestor.group_name.as_deref().unwrap_or("") != name {
                    return Err(STALE_REF);
                }
                if !name.is_empty() {
                    bounds.push(
                        self.verify_bounds(&ancestor.path, &reference.ancestors[..index])
                            .await?,
                    );
                }
            }
            parent = &ancestor.path;
        }
        self.check_parent(&reference.node, parent).await?;
        let (role, state) = self.tree.role_and_state(reference.node.as_str()).await?;
        if role != reference.role
            || !searchable_branch(role, state)
            || role == TABLE_CELL && !native_tree_cell(&reference.ancestors)
        {
            return Err(STALE_REF);
        }
        let kind = group_role(role)
            .or_else(|| control_role(role, state))
            .ok_or(STALE_REF)?;
        let rect = self
            .verify_bounds(&reference.node, &reference.ancestors)
            .await?;
        let name = self.label(&reference.node).await?;
        if name != reference.name {
            return Err(STALE_REF);
        }
        bounds.push(rect);
        let matched = self.tree.matched_control(
            &self.path,
            reference.node.clone(),
            AccessibleControl {
                name: name.clone(),
                role: kind.to_owned(),
                state: state.control_state(),
                bounds: rect,
            },
        );
        Ok((
            ResolvedElement {
                scope: self.scope.clone(),
                matched,
                fields: fields(role, kind, &name, state),
                editable: kind == "text_field" && state.has(EDITABLE) && !state.has(READ_ONLY),
            },
            bounds,
        ))
    }
}

impl Window {
    async fn check_activation(
        &self,
        element: &ElementRef,
        resolved: &ResolvedElement,
    ) -> LookupResult<()> {
        let control = &resolved.matched.control;
        self.tree
            .check_click_descendants(&element.node, control.bounds, &self.scope, &control.role)
            .await
    }
}

pub(in crate::desktop) async fn resolve_element(
    sharing: &Sharing,
    element: &ElementRef,
    for_click: bool,
) -> Result<ResolvedElement, crate::desktop::AccessibleTargetFailure> {
    use crate::desktop::AccessibleTargetFailure;
    let _trace = crate::desktop::diagnostics::Span::begin("provider reference check");
    let stale = |reason| AccessibleTargetFailure::new("stale_ref", reason);
    timeout(INSPECT_TIME, async {
        let window = Window::open(sharing, Some(element), None)
            .await
            .map_err(stale)?;
        let (resolved, bounds) = window.resolve(element).await.map_err(stale)?;
        if for_click {
            if group_role(element.role).is_some() {
                return Err(AccessibleTargetFailure::new(
                    "ineligible",
                    "Select a control inside the group.",
                ));
            }
            window
                .check_activation(element, &resolved)
                .await
                .map_err(AccessibleTargetFailure::unavailable)?;
        }
        sharing
            .recheck_accessibility_scope(&window.scope, &bounds)
            .await
            .map_err(|_| stale(SCOPE_ERROR))?;
        Ok(resolved)
    })
    .await
    .map_err(|_| AccessibleTargetFailure::unavailable("The accessibility provider timed out."))?
}

fn native_tree_cell(ancestors: &[Ancestor]) -> bool {
    ancestors.iter().any(|a| a.role == TREE_TABLE)
        && !ancestors
            .iter()
            .any(|a| document_role(a.role) || a.role == 60)
}

fn has_document_ancestor(ancestors: &[Ancestor]) -> bool {
    ancestors
        .iter()
        .any(|ancestor| document_role(ancestor.role))
}

struct Pending {
    path: OwnedObjectPath,
    ancestors: Vec<Ancestor>,
    parent: Option<usize>,
}

// Siblings take turns, and each branch divides its own turns among its
// children. For two lists this yields 1, 3, 5, ... and 2, 4, 6, ... regardless
// of their sizes. A single-child wrapper preserves the exact same schedule.
#[derive(Clone, Copy)]
struct Turns {
    first: u64,
    stride: u64,
}

impl Turns {
    const ROOT: Self = Self {
        first: 1,
        stride: 1,
    };

    fn child(self, index: usize, width: usize) -> Self {
        Self {
            first: self
                .first
                .saturating_add(self.stride.saturating_mul(index as u64)),
            stride: self.stride.saturating_mul(width as u64),
        }
    }
}

struct Frontier {
    nodes: BTreeMap<(u64, usize), (Turns, Pending)>,
    sequence: usize,
    routes: HashSet<OwnedObjectPath>,
    limit: usize,
}

impl Frontier {
    fn new(limit: usize, routes: HashSet<OwnedObjectPath>) -> Self {
        Self {
            nodes: BTreeMap::new(),
            sequence: 0,
            routes,
            limit,
        }
    }

    // Keep the earliest turns in the bounded queue. Break ties in provider
    // order, including when deep branches saturate the counter.
    fn enqueue(
        &mut self,
        turns: Turns,
        children: Vec<OwnedObjectPath>,
        ancestors: &[Ancestor],
        parent: Option<usize>,
    ) -> bool {
        if ancestors.len() >= MAX_DEPTH {
            return children.is_empty();
        }
        let complete = self.nodes.len() + children.len() <= self.limit;
        let width = children.len();
        for (index, path) in children.into_iter().enumerate() {
            let turn = if self.routes.contains(&path) {
                Turns {
                    first: 0,
                    stride: 1,
                }
            } else {
                turns.child(index, width)
            };
            if self.nodes.len() == self.limit
                && let Some(last) = self.nodes.last_entry()
            {
                if last.key().0 <= turn.first {
                    continue;
                }
                last.remove();
            }
            let node = Pending {
                path,
                ancestors: ancestors.to_vec(),
                parent,
            };
            self.nodes.insert((turn.first, self.sequence), (turn, node));
            self.sequence += 1;
        }
        complete
    }

    fn pop(&mut self) -> Option<(Turns, Pending)> {
        self.nodes.pop_first().map(|(_, item)| item)
    }
}

struct StatusWitness {
    path: OwnedObjectPath,
    ancestors: Vec<Ancestor>,
    role: u32,
    bounds: Region,
}

#[derive(Default)]
struct Visit {
    status_match: Option<StatusWitness>,
    candidate: Option<InspectedNode>,
    incomplete: bool,
    unlocated_icons: bool,
}

const STATUS_BAR: u32 = 54;
const LABEL: u32 = 29;
const STATIC_TEXT: u32 = 116;
const LANDMARK: u32 = 110;

fn status_branch(role: u32, states: StateSet) -> bool {
    searchable_branch(role, states) && !document_role(role) && !states.has(EDITABLE) && role != 79
}

fn status_label(role: u32, ancestors: &[Ancestor]) -> bool {
    role == STATUS_BAR
        || matches!(role, LABEL | STATIC_TEXT) && ancestors.iter().any(|a| a.role == STATUS_BAR)
}

fn matches_query(query: Option<&str>, name: &str, role: &str) -> bool {
    query.is_none_or(|query| name.to_lowercase().contains(query) || role.contains(query))
}

impl Window {
    // Collection is only a hint. A missing, slow or incomplete implementation
    // changes exploration order but cannot bypass the normal ancestor checks.
    async fn prefer_routes(
        &self,
        root: &OwnedObjectPath,
        rule: CollectionRule,
        routes: &mut HashSet<OwnedObjectPath>,
    ) -> Vec<OwnedObjectPath> {
        let Ok(Some(targets)) = self.tree.collection_matches(root, rule).await else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for target in targets.into_iter().take(4) {
            if let Ok(Some(parents)) = self.tree.visible_parents(&self.path, &target).await
                && (root == &self.path || parents.contains_key(root))
            {
                routes.extend(parents.into_keys());
                found.push(target);
            }
        }
        found
    }

    async fn priority_routes(&self, document_only: bool) -> HashSet<OwnedObjectPath> {
        let mut focus = CollectionRule::for_roles(0..=130);
        focus.states[0] |= 1 << FOCUSED;
        let mut routes = HashSet::new();
        let mut content = HashSet::new();
        let _ = timeout(PRIORITY_LOOKUP_TIME, async {
            tokio::join!(self.prefer_routes(&self.path, focus, &mut routes), async {
                if document_only {
                    let docs = CollectionRule::for_roles((0..=130).filter(|&r| document_role(r)));
                    let mut main = CollectionRule::for_roles([LANDMARK]);
                    main.attributes.insert("xml-roles".into(), "main".into());
                    for doc in self.prefer_routes(&self.path, docs, &mut content).await {
                        self.prefer_routes(&doc, main.clone(), &mut content).await;
                    }
                }
            });
        })
        .await;
        routes.extend(content);
        routes
    }

    async fn children(
        &self,
        path: &OwnedObjectPath,
        limit: usize,
    ) -> LookupResult<(Vec<OwnedObjectPath>, bool)> {
        let children: Vec<ObjectRef> = call(
            &self.tree.bus,
            &self.tree.application,
            path.as_str(),
            ACCESSIBLE,
            "GetChildren",
            &(),
        )
        .await
        .map_err(|_| TREE_ERROR)?;
        let mut partial = false;
        let mut result = Vec::new();
        for (owner, path) in children {
            if path.as_str() == NULL {
                continue;
            }
            if owner != self.tree.application || path.as_str() == ROOT || result.len() >= limit {
                partial = true;
            } else {
                result.push(path);
            }
        }
        Ok((result, partial))
    }

    // Before reading Name, reconfirm the full provider path and screen hit. This
    // mode never requests Text, Value, Description or ordinary control names.
    async fn status_name(
        &self,
        path: &OwnedObjectPath,
        ancestors: &[Ancestor],
        role: u32,
        query: &str,
    ) -> LookupResult<Option<(String, Region)>> {
        let mut parent = &self.path;
        for ancestor in ancestors {
            self.check_parent(&ancestor.path, parent).await?;
            let (current, states) = self.tree.role_and_state(ancestor.path.as_str()).await?;
            if current != ancestor.role || !status_branch(current, states) {
                return Err(STALE_REF);
            }
            parent = &ancestor.path;
        }
        self.check_parent(path, parent).await?;
        let (current, states) = self.tree.role_and_state(path.as_str()).await?;
        if current != role || !status_branch(current, states) {
            return Err(STALE_REF);
        }
        let bounds = self.verify_bounds(path, ancestors).await?;
        let name = self.label(path).await?;
        Ok((name.to_lowercase() == query).then_some((name, bounds)))
    }

    async fn visit(
        &self,
        pending: Pending,
        query: Option<&str>,
        document_only: bool,
        match_status: bool,
        visit: &mut Visit,
    ) -> LookupResult<Option<Pending>> {
        let Pending {
            path,
            mut ancestors,
            parent,
        } = pending;
        let provider_parent = ancestors.last().map_or(&self.path, |last| &last.path);
        let (role, states) = self.tree.role_and_state(path.as_str()).await?;
        if let Err(error) = self.check_parent(&path, provider_parent).await {
            // Some file managers advertise their icon pane as a scroll-pane
            // child, but its reverse parent link is null. It confers no scope
            // to publish item names or handles. Report the visual limitation.
            if role == 30 && ancestors.last().is_some_and(|parent| parent.role == 49) {
                let child: zbus::Result<(ObjectRef,)> = call(
                    &self.tree.bus,
                    &self.tree.application,
                    path.as_str(),
                    ACCESSIBLE,
                    "GetChildAtIndex",
                    &(0i32,),
                )
                .await;
                if let Ok(((owner, first),)) = child
                    && owner == self.tree.application
                    && first.as_str() != NULL
                    && self.tree.role_and_state(first.as_str()).await?.0 == ICON
                {
                    visit.unlocated_icons = true;
                }
            }
            return Err(error);
        }
        if match_status {
            if !status_branch(role, states) {
                return Ok(None);
            }
            if status_label(role, &ancestors)
                && let Some(query) = query
                && let Some((_, bounds)) = self.status_name(&path, &ancestors, role, query).await?
            {
                visit.status_match = Some(StatusWitness {
                    path,
                    ancestors,
                    role,
                    bounds,
                });
                return Ok(None);
            }
            ancestors.push(Ancestor {
                path: path.clone(),
                role,
                group_name: None,
            });
            return Ok(Some(Pending {
                path,
                ancestors,
                parent,
            }));
        }
        if !searchable_branch(role, states)
            && self
                .embedded_file_chooser(&path, &ancestors, role, states)
                .await?
                .is_none()
        {
            if role == ICON
                && states.0 == 0
                && ancestors.last().is_some_and(|parent| parent.role == 30)
            {
                visit.unlocated_icons = true;
            }
            return Ok(None);
        }
        if document_role(role) && states.is_showing() {
            self.tree.prime_document_geometry(&path).await;
        }
        let mut group_name = None;
        let group = group_role(role);
        // Verify outer groups as usual so the reference retains its full
        // ancestry. Ordinary controls outside documents need no label reads.
        if (group.is_some() || !document_only || has_document_ancestor(&ancestors))
            && let Some(kind) = group.or_else(|| control_role(role, states))
            && (role != TABLE_CELL || native_tree_cell(&ancestors))
        {
            let name = self.label(&path).await?;
            if (!name.is_empty() || group.is_none() && role != TABLE_CELL)
                && (group.is_some() || matches_query(query, &name, kind))
            {
                // A tab or other wrapper can have no independent on-screen
                // rectangle even though its children are visible. Each child
                // still has to pass its own window, bounds and hit checks.
                let bounds = match self.verify_bounds(&path, &ancestors).await {
                    Ok(bounds) => Some(bounds),
                    Err(error) if group.is_some() => return Err(error),
                    Err(_) => {
                        visit.incomplete = true;
                        None
                    }
                };
                if let Some(bounds) = bounds {
                    if group.is_some() {
                        group_name = Some(name.clone());
                    }
                    let identity = ElementRef {
                        tree: self.tree.clone(),
                        xid: self.scope.xid,
                        pid: self.scope.pid,
                        window: self.path.clone(),
                        ancestors: ancestors.clone(),
                        node: path.clone(),
                        role,
                        name: name.clone(),
                    };
                    visit.candidate = Some(InspectedNode {
                        identity,
                        parent,
                        editable: states.has(EDITABLE),
                        fields: fields(role, kind, &name, states),
                        bounds,
                    });
                }
            }
        }
        if states.has(EDITABLE) || role == 79 {
            return Ok(None);
        }
        ancestors.push(Ancestor {
            path: path.clone(),
            role,
            group_name,
        });
        Ok(Some(Pending {
            path,
            ancestors,
            parent,
        }))
    }
}

pub(in crate::desktop) async fn inspect(
    sharing: &Sharing,
    query: Option<&str>,
    within: Option<&ElementRef>,
    document_only: bool,
    match_status: bool,
) -> Result<Inspection, String> {
    let _trace = crate::desktop::diagnostics::Span::begin("provider traversal");
    timeout(
        INSPECT_TIME,
        inspect_inner(sharing, query, within, document_only, match_status),
    )
    .await
    .map_err(|_| "The accessibility provider timed out.")?
    .map_err(str::to_owned)
}

async fn inspect_inner(
    sharing: &Sharing,
    query: Option<&str>,
    within: Option<&ElementRef>,
    document_only: bool,
    match_status: bool,
) -> LookupResult<Inspection> {
    let window = Window::open(sharing, within, None).await?;
    let node_limit = if document_only {
        MAX_DOCUMENT_NODES
    } else {
        MAX_NODES
    };
    let queue_limit = if document_only {
        MAX_DOCUMENT_QUEUE
    } else {
        MAX_NODES
    };
    let query = query.map(|text| text.trim().to_lowercase());
    let mut visited = HashSet::new();
    let mut candidates = Vec::new();
    let mut partial = None;
    let mut unlocated_icons = false;
    let mut witness = None;
    let routes = if within.is_none() && !match_status {
        window.priority_routes(document_only).await
    } else {
        HashSet::new()
    };
    let mut pending = Frontier::new(queue_limit, routes);
    let root = Turns::ROOT;
    let mut ancestor_bounds = Vec::new();
    if let Some(reference) = within {
        let (_, bounds) = window.resolve(reference).await?;
        ancestor_bounds = bounds;
        if !pending.enqueue(
            root,
            vec![reference.node.clone()],
            &reference.ancestors,
            None,
        ) {
            partial = Some("traversal_limit");
        }
    } else {
        let (children, incomplete) = window.children(&window.path, queue_limit).await?;
        if incomplete {
            partial = Some("unverifiable_subtree");
        }
        visited.insert(window.path.clone());
        pending.enqueue(root, children, &[], None);
    }
    let deadline = Instant::now() + SCAN_TIME;
    'scan: while !pending.nodes.is_empty() {
        let mut batch = Vec::with_capacity(SCAN_CONCURRENCY);
        while batch.len() < SCAN_CONCURRENCY && visited.len() < node_limit {
            let Some((turn, node)) = pending.pop() else {
                break;
            };
            if visited.insert(node.path.clone()) {
                batch.push((turn, node));
            } else {
                partial = Some("unverifiable_subtree");
            }
        }
        if batch.is_empty() {
            if visited.len() >= node_limit {
                partial = Some("traversal_limit");
            }
            break;
        }

        // The parent branches are already verified. Read sibling branches
        // concurrently so a stalled read cannot hide siblings that completed.
        let visits = batch.into_iter().enumerate().map(|(index, (turn, node))| {
            let window = &window;
            let query = query.as_deref();
            async move {
                let mut visit = Visit::default();
                let expansion = async {
                    let Some(parent) = window
                        .visit(node, query, document_only, match_status, &mut visit)
                        .await?
                    else {
                        return Ok(None);
                    };
                    if within.is_some_and(|target| {
                        target.node == parent.path && group_role(target.role).is_none()
                    }) {
                        return Ok(None);
                    }
                    let (children, incomplete) = window.children(&parent.path, queue_limit).await?;
                    visit.incomplete |= incomplete;
                    Ok::<_, &'static str>(Some((parent, children)))
                }
                .await;
                (index, turn, visit, expansion)
            }
        });
        let mut observations = stream::iter(visits).buffer_unordered(SCAN_CONCURRENCY);
        let mut completed = Vec::with_capacity(SCAN_CONCURRENCY);
        let timed_out = timeout_at(deadline, async {
            while let Some(observation) = observations.next().await {
                completed.push(observation);
            }
        })
        .await
        .is_err();
        // Preserve queue order independently of when the provider replied.
        completed.sort_unstable_by_key(|(index, ..)| *index);
        for (_, turn, visit, expansion) in completed {
            if let Some(found) = visit.status_match {
                witness = Some(found);
                break 'scan;
            }
            unlocated_icons |= visit.unlocated_icons;
            let group = visit
                .candidate
                .as_ref()
                .is_some_and(|candidate| group_role(candidate.identity.role).is_some())
                .then_some(candidates.len());
            if let Some(candidate) = visit.candidate {
                candidates.push((turn.first, candidate));
            }
            if visit.incomplete || expansion.is_err() {
                partial = Some("unverifiable_subtree");
            }
            if let Ok(Some((parent, children))) = expansion
                && !pending.enqueue(turn, children, &parent.ancestors, group.or(parent.parent))
            {
                partial = Some("traversal_limit");
            }
        }
        if timed_out {
            partial = Some("time_limit");
            break 'scan;
        }
    }

    let mut status_match = None;
    if let Some(witness) = witness {
        let current = window
            .status_name(
                &witness.path,
                &witness.ancestors,
                witness.role,
                query.as_deref().unwrap_or_default(),
            )
            .await;
        match current {
            Ok(Some((name, bounds))) if bounds == witness.bounds => {
                status_match = Some(name);
                ancestor_bounds.push(bounds);
            }
            Ok(_) => partial = Some("status_changed"),
            Err(_) => partial = Some("status_unverifiable"),
        }
    }

    // A provider can replace its top-level accessible object without changing
    // the X11 drawable. Discard a scan from the old provider window.
    if window.tree.find_window(&window.scope).await? != (window.path.clone(), window.origin) {
        return Err(SCOPE_ERROR);
    }
    let (current, visible) = sharing
        .accessibility_visible_regions()
        .await
        .map_err(|_| SCOPE_ERROR)?;
    if current != window.scope
        || !ancestor_bounds
            .iter()
            .all(|&b| current.contains_visible(&visible, b))
    {
        return Err(SCOPE_ERROR);
    }
    let nodes = select_nodes(
        candidates,
        document_only,
        query.as_deref(),
        |bounds| current.contains_visible(&visible, bounds),
        &mut partial,
    );
    Ok(Inspection {
        status_match,
        focus: Some(crate::input::KeyboardFocus {
            leaf: window.scope.focus,
            managed_window: Some(window.scope.xid),
        }),
        nodes,
        traversal: document_only.then_some((visited.len(), node_limit)),
        partial_reason: if unlocated_icons {
            Some("icon_geometry_unavailable")
        } else {
            partial
        },
    })
}

// A truncated response must still identify the row or group of every
// selected control. Never spend the last slot on a context-free child.
fn fit_results(
    mut ranked: Vec<(bool, bool, u64, usize)>,
    parent: impl Fn(usize) -> Option<usize>,
    partial: &mut Option<&'static str>,
) -> HashSet<usize> {
    ranked.sort_unstable();
    let mut included = HashSet::new();
    let mut context = Vec::new();
    for (_, _, _, index) in ranked {
        if included.contains(&index) {
            continue;
        }
        if included.len() == MAX_RESULTS {
            partial.get_or_insert("more_controls_available");
            break;
        }
        context.clear();
        let mut cursor = Some(index);
        while let Some(i) = cursor.filter(|i| !included.contains(i)) {
            context.push(i);
            cursor = parent(i);
        }
        if included.len() + context.len() <= MAX_RESULTS {
            included.extend(context.drain(..));
        } else {
            partial.get_or_insert("more_controls_available");
        }
    }
    included
}

fn select_nodes(
    candidates: Vec<(u64, InspectedNode)>,
    document_only: bool,
    query: Option<&str>,
    visible: impl Fn(Region) -> bool,
    partial: &mut Option<&'static str>,
) -> Vec<InspectedNode> {
    let mut eligible = Vec::with_capacity(candidates.len());
    let mut ranked = Vec::new();
    let in_scope =
        |i: usize| !document_only || has_document_ancestor(&candidates[i].1.identity.ancestors);
    for (index, (turn, node)) in candidates.iter().enumerate() {
        let ok = visible(node.bounds) && node.parent.is_none_or(|parent| eligible[parent]);
        eligible.push(ok);
        if !ok {
            partial.get_or_insert("unverifiable_subtree");
            continue;
        }
        let role = node.fields["role"].as_str().unwrap_or_default();
        if in_scope(index) && matches_query(query, &node.identity.name, role) {
            // Keep focused controls first. Include their context as a unit,
            // before filling spare slots with standalone groups.
            ranked.push((
                node.fields["focused"] != true,
                group_role(node.identity.role).is_some(),
                *turn,
                index,
            ));
        }
    }
    let included = fit_results(
        ranked,
        |i| candidates[i].1.parent.filter(|&parent| in_scope(parent)),
        partial,
    );
    // Restore provider traversal order so parent indices precede children.
    let mut nodes = Vec::new();
    let mut positions = vec![None; candidates.len()];
    for (i, (_, mut node)) in candidates.into_iter().enumerate() {
        if included.contains(&i) {
            if document_only {
                node.fields["bounds"] = json!(node.bounds);
            }
            node.parent = node.parent.and_then(|idx| positions[idx]);
            positions[i] = Some(nodes.len());
            nodes.push(node);
        }
    }
    nodes
}

/// Resolve exact-name uniqueness with the legacy resolver, which can use the
/// provider's filtered Collection. A partial overview cannot establish uniqueness.
pub(in crate::desktop) async fn unique_reference(
    sharing: &Sharing,
    query: &ControlQuery,
) -> Result<Option<InspectedNode>, String> {
    timeout(INSPECT_TIME, async {
        let window = Window::open(sharing, None, None).await?;
        let controls = window
            .tree
            .find_controls(&window.path, window.origin, &window.scope, query)
            .await?;
        let [target] = controls.as_slice() else {
            return Ok(None);
        };
        let (node, bounds) = reference_for_match(&window, target).await?;
        sharing
            .recheck_accessibility_scope(&window.scope, &bounds)
            .await
            .map_err(|_| SCOPE_ERROR)?;
        Ok(Some(node))
    })
    .await
    .map_err(|_| "The accessibility provider timed out.")?
    .map_err(str::to_owned)
}

async fn reference_for_match(
    window: &Window,
    target: &MatchedControl,
) -> LookupResult<(InspectedNode, Vec<Region>)> {
    if target.identity.application != window.tree.application
        || target.identity.window != window.path
    {
        return Err(STALE_REF);
    }
    let node = &target.identity.node;
    let parents = window
        .tree
        .visible_parents(&window.path, node)
        .await?
        .ok_or(STALE_REF)?;
    let mut path = node;
    let mut ancestors = Vec::new();
    while let Some(parent) = parents.get(path) {
        path = parent;
        if parent == &window.path {
            break;
        }
        let (role, state) = window.tree.role_and_state(parent.as_str()).await?;
        if !searchable_branch(role, state) || state.has(EDITABLE) || role == 79 {
            return Err(STALE_REF);
        }
        let group_name = if group_role(role).is_some() {
            let name = window.label(parent).await?;
            (!name.is_empty()).then_some(name)
        } else {
            None
        };
        ancestors.push(Ancestor {
            path: parent.clone(),
            role,
            group_name,
        });
    }
    if path != &window.path {
        return Err(STALE_REF);
    }
    ancestors.reverse();
    let (role, states) = window.tree.role_and_state(node.as_str()).await?;
    let identity = ElementRef {
        tree: window.tree.clone(),
        xid: window.scope.xid,
        pid: window.scope.pid,
        window: window.path.clone(),
        ancestors,
        node: node.clone(),
        role,
        name: target.control.name.clone(),
    };
    let (resolved, bounds) = window.resolve(&identity).await?;
    window.check_activation(&identity, &resolved).await?;
    if !target.same_target(&resolved.matched) {
        return Err(STALE_REF);
    }

    Ok((
        InspectedNode {
            identity,
            parent: None,
            editable: states.has(EDITABLE),
            fields: resolved.fields,
            bounds: resolved.matched.control.bounds,
        },
        bounds,
    ))
}

// Enrich only the original, exact matches. A change to the focused native
// window, provider identity, control geometry or ancestry invalidates the reply.
pub(in crate::desktop) async fn ambiguity_candidates(
    sharing: &Sharing,
    scope: &AccessibilityScope,
    matches: &[MatchedControl],
) -> Option<Vec<InspectedNode>> {
    if !(2..=MAX_MATCHES).contains(&matches.len()) {
        return None;
    }
    timeout(INSPECT_TIME, async {
        let window = Window::open(sharing, None, Some(scope)).await?;
        let mut candidates = Vec::new();
        let mut all_bounds = Vec::new();
        for target in matches {
            let (mut node, bounds) = reference_for_match(&window, target).await?;
            let groups: Vec<_> = node
                .identity
                .ancestors
                .iter()
                .filter_map(|ancestor| ancestor.group_name.as_deref())
                .collect();
            if !groups.is_empty() {
                node.fields["groups"] = json!(groups);
            }
            candidates.push(node);
            all_bounds.extend(bounds);
        }
        sharing
            .recheck_accessibility_scope(scope, &all_bounds)
            .await
            .map_err(|_| SCOPE_ERROR)?;
        Ok::<_, &'static str>(candidates)
    })
    .await
    .ok()?
    .ok()
}

#[cfg(test)]
mod discovery_tests;

#[cfg(test)]
mod status_tests {
    use super::*;
    #[test]
    fn status_evidence_excludes_documents_private_fields_and_unrelated_labels() {
        let visible = StateSet((1 << SHOWING) | (1 << VISIBLE));
        let bar = Ancestor {
            path: OwnedObjectPath::try_from("/bar").unwrap(),
            role: STATUS_BAR,
            group_name: None,
        };
        assert!(status_branch(STATUS_BAR, visible));
        assert!(status_label(STATUS_BAR, &[]));
        for role in [LABEL, STATIC_TEXT] {
            assert!(status_label(role, std::slice::from_ref(&bar)));
            assert!(!status_label(role, &[]));
        }
        for role in [PASSWORD_TEXT, 79, DOCUMENT_WEB, 82, 92, 93, 94, 96] {
            assert!(!status_branch(role, visible));
        }
        assert!(!status_branch(
            STATUS_BAR,
            StateSet(visible.0 | 1 << EDITABLE)
        ));
        assert!(!status_branch(STATUS_BAR, StateSet(0)));
        assert!(!status_label(43, std::slice::from_ref(&bar)));
    }
}
