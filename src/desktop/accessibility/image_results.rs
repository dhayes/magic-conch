use super::*;
use crate::observation::ImageResultQuery;

const TABLE: u32 = 55;
const TABLE_CELL: u32 = 56;
const TABLE_ROW: u32 = 90;
const TEXT: &str = "org.a11y.atspi.Text";
const DOCUMENT_WEB: u32 = 95;
const IMAGE: u32 = 27;
const LINK: u32 = 88;
const BUTTON: u32 = 43;
const TOGGLE_BUTTON: u32 = 62;
const PUSH_BUTTON_MENU: u32 = 129;
const MAX_ONSCREEN_IMAGES: usize = 128;

const GRID_ERROR: &str = "A single visible image-results grid could not be verified.";
const ORDER_ERROR: &str = "The visible image results could not be put in a reliable order.";
const THUMBNAIL_ERROR: &str = "A visible result's thumbnail or control could not be verified.";
const CLIPPED_ERROR: &str = "A result in the requested range is partly outside the shared window.";
const NOT_VISIBLE: &str = "The requested image result is not visible in the verified grid.";

type ParentRoute = HashMap<OwnedObjectPath, OwnedObjectPath>;

#[derive(Debug)]
pub(in crate::desktop) struct ImageResultFailure {
    pub(in crate::desktop) status: &'static str,
    pub(in crate::desktop) reason: String,
}

impl ImageResultFailure {
    fn new(status: &'static str, reason: &'static str) -> Self {
        Self {
            status,
            reason: reason.to_owned(),
        }
    }
}

impl From<&'static str> for ImageResultFailure {
    fn from(reason: &'static str) -> Self {
        Self::new("unavailable", reason)
    }
}

pub(in crate::desktop) async fn image_result(
    scope: &AccessibilityScope,
    query: &ImageResultQuery,
    for_click: bool,
) -> Result<MatchedControl, ImageResultFailure> {
    tokio::time::timeout(
        LOOKUP_TIMEOUT,
        resolve_image_result(scope, query, for_click),
    )
    .await
    .map_err(|_| "The image-results lookup timed out.")?
}

async fn resolve_image_result(
    scope: &AccessibilityScope,
    query: &ImageResultQuery,
    for_click: bool,
) -> Result<MatchedControl, ImageResultFailure> {
    let ordinal = query.ordinal;
    let tree = Tree::connect(scope).await?;
    let (window, origin) = tree.find_window(scope).await?;
    let (document, document_parents) = tree.visible_document(&window).await?;
    let viewport = tree.document_viewport(&document, origin, scope).await?;
    let mut groups = Vec::new();
    for node in tree
        .collection_matches(&document, CollectionRule::for_roles([TABLE]))
        .await?
        .ok_or(GRID_ERROR)?
    {
        let (role, state) = tree.role_and_state(node.as_str()).await?;
        if role == TABLE
            && state.is_showing()
            && tree.xml_role(&node).await?.as_deref() == Some("grid")
            && image_collection_name(
                &tree.property::<String>(node.as_str(), "Name").await?,
                query.collection_name.as_deref(),
            )
            && is_onscreen(
                tree.extents(node.as_str(), SCREEN).await?,
                viewport,
                scope.monitor,
            )
            && tree.visible_parents(&document, &node).await?.is_some()
        {
            groups.push(node);
        }
    }
    let group = match groups.as_slice() {
        [group] => group,
        [] => return Err(GRID_ERROR.into()),
        _ => return Err(ImageResultFailure::new("ambiguous", GRID_ERROR)),
    };
    // Enumerate cells independently so an inaccessible thumbnail cannot shift later ordinals.
    let cells = tree.visible_cells(group, viewport, scope.monitor).await?;
    let images = tree
        .collection_matches(group, CollectionRule::for_roles([IMAGE]))
        .await?
        .ok_or(GRID_ERROR)?;
    let onscreen = stream::iter(images.into_iter().map(|node| async {
        let screen = tree.extents(node.as_str(), SCREEN).await?;
        Ok::<_, &'static str>(
            is_onscreen(screen, viewport, scope.monitor).then_some((node, screen)),
        )
    }))
    .buffered(16)
    .try_filter_map(|candidate| async { Ok(candidate) })
    .try_collect::<Vec<_>>()
    .await?;
    if onscreen.len() > MAX_ONSCREEN_IMAGES {
        return Err(LIMIT_ERROR.into());
    }
    let mut candidates = stream::iter(onscreen.into_iter().map(|(node, screen)| {
        let tree = &tree;
        let document = &document;
        async move { tree.thumbnail(document, node, screen, group).await }
    }))
    .buffered(16)
    .try_filter_map(|candidate| async { Ok(candidate) })
    .try_collect::<Vec<_>>()
    .await?;
    let ambiguous = |reason| ImageResultFailure::new("ambiguous", reason);
    deduplicate(&mut candidates).map_err(ambiguous)?;
    let positioned = place_in_cells(&cells, candidates).map_err(ambiguous)?;
    let direction = tree.grid_direction(group).await;
    let mut ranked = order(positioned, direction).map_err(ambiguous)?;
    ranked.truncate(ordinal);

    let mut verified = stream::iter(ranked.into_iter().map(|tile| {
        let tree = &tree;
        let window = &window;
        let document_parents = &document_parents;
        async move {
            let bounds = shared_bounds(tile.screen, scope)
                .filter(|_| contains(viewport, tile.screen))
                .ok_or(CLIPPED_ERROR)?;
            let mut parents = tile.parents.clone();
            parents.extend(document_parents.clone());
            tree.verify_control(window, &tile.image, &parents, tile.screen, origin)
                .await?;
            Ok::<_, &'static str>((tile, bounds))
        }
    }))
    .buffered(8)
    .try_collect::<Vec<_>>()
    .await?;

    if ordinal == 0 || verified.len() < ordinal {
        return Err(ImageResultFailure::new("not_found", NOT_VISIBLE));
    }
    let (tile, bounds) = verified.pop().ok_or(NOT_VISIBLE)?;
    if for_click {
        tree.check_click_descendants(&tile.image, bounds, scope, "image")
            .await?;
    }
    let image_name: String = tree.property(tile.image.as_str(), "Name").await?;
    let name = if image_name.trim().is_empty() {
        tree.property(tile.control.as_str(), "Name").await?
    } else {
        image_name
    };
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
        return Err(THUMBNAIL_ERROR.into());
    }
    let mut result = tree.matched_control(
        &window,
        tile.control,
        AccessibleControl {
            name: name.to_owned(),
            role: tile.role.to_owned(),
            state: tile.state.control_state(),
            bounds,
        },
    );
    result.identity.thumbnail = Some(tile.image);
    result.preceding = verified
        .into_iter()
        .map(|(tile, bounds)| (tile.image, bounds))
        .collect();
    Ok(result)
}

#[derive(Clone)]
struct GridCell {
    row: OwnedObjectPath,
    bounds: Geometry,
}

struct Thumbnail {
    image: OwnedObjectPath,
    control: OwnedObjectPath,
    parents: ParentRoute,
    role: &'static str,
    state: StateSet,
    screen: Geometry,
}

impl Tree {
    async fn document_viewport(
        &self,
        document: &OwnedObjectPath,
        origin: (i32, i32),
        scope: &AccessibilityScope,
    ) -> LookupResult<Geometry> {
        let (screen, local) = tokio::try_join!(
            self.extents(document.as_str(), SCREEN),
            self.extents(document.as_str(), WINDOW),
        )?;
        // Firefox can expose the browser viewport only in WINDOW coordinates.
        let viewport = Geometry {
            x: local.x.checked_add(origin.0).ok_or(SCOPE_ERROR)?,
            y: local.y.checked_add(origin.1).ok_or(SCOPE_ERROR)?,
            ..local
        };
        if local.width <= 0
            || local.height <= 0
            || (screen.width > 0 && screen.height > 0 && screen != viewport)
            || !contains(scope.window, viewport)
        {
            return Err(SCOPE_ERROR);
        }
        Ok(viewport)
    }

    async fn visible_document(
        &self,
        window: &OwnedObjectPath,
    ) -> LookupResult<(OwnedObjectPath, ParentRoute)> {
        let documents = self
            .collection_matches(window, CollectionRule::for_roles([DOCUMENT_WEB]))
            .await?
            .ok_or(GRID_ERROR)?;
        let mut visible = None;
        for document in documents {
            let (role, state) = self.role_and_state(document.as_str()).await?;
            if role != DOCUMENT_WEB || !state.is_showing() {
                continue;
            }
            if let Some(parents) = self.visible_parents(window, &document).await? {
                if visible.is_some() {
                    return Err(GRID_ERROR);
                }
                visible = Some((document, parents));
            }
        }
        visible.ok_or(GRID_ERROR)
    }

    async fn thumbnail(
        &self,
        document: &OwnedObjectPath,
        image: OwnedObjectPath,
        screen: Geometry,
        target_group: &OwnedObjectPath,
    ) -> LookupResult<Option<Thumbnail>> {
        let (role, state) = self.role_and_state(image.as_str()).await?;
        if role != IMAGE || !state.is_showing() {
            return Err(TREE_ERROR);
        }
        let mut parents = HashMap::new();
        let mut current = image.clone();
        let mut control: Option<(OwnedObjectPath, &'static str, StateSet)> = None;
        let mut in_group = false;
        for _ in 0..MAX_DEPTH {
            let (owner, parent): ObjectRef = self.property(current.as_str(), "Parent").await?;
            if owner != self.application || matches!(parent.as_str(), NULL | ROOT) {
                return Err(TREE_ERROR);
            }
            if parent == current || parents.insert(current, parent.clone()).is_some() {
                return Err(TREE_ERROR);
            }
            if parent == *document {
                if !in_group {
                    return Ok(None);
                }
                let (control, role, state) = control.ok_or(THUMBNAIL_ERROR)?;
                if !contains(self.extents(control.as_str(), SCREEN).await?, screen) {
                    return Err(THUMBNAIL_ERROR);
                }
                return Ok(Some(Thumbnail {
                    image,
                    control,
                    parents,
                    role,
                    state,
                    screen,
                }));
            }
            let (role, state) = self.role_and_state(parent.as_str()).await?;
            if !state.is_showing()
                || role == DOCUMENT_WEB
                || role == PASSWORD_TEXT
                || is_window(role)
            {
                return Ok(None);
            }
            if !in_group
                && control.is_none()
                && matches!(role, BUTTON | TOGGLE_BUTTON | LINK | PUSH_BUTTON_MENU)
            {
                let role = control_role(role, state).ok_or(THUMBNAIL_ERROR)?;
                control = Some((parent.clone(), role, state));
            }
            let semantic_role = self.xml_role(&parent).await?;
            if semantic_role.as_deref().is_some_and(|roles| {
                roles.split_ascii_whitespace().any(|role| {
                    matches!(
                        role,
                        "navigation"
                            | "search"
                            | "banner"
                            | "complementary"
                            | "contentinfo"
                            | "dialog"
                            | "alertdialog"
                            | "menu"
                            | "menubar"
                            | "toolbar"
                            | "tablist"
                    )
                })
            }) {
                return Ok(None);
            }
            if parent == *target_group {
                in_group = true;
            }
            current = parent;
        }
        Err(LIMIT_ERROR)
    }

    async fn xml_role(&self, node: &OwnedObjectPath) -> LookupResult<Option<String>> {
        let mut attributes = self.attributes(node).await?;
        Ok(attributes.remove("xml-roles"))
    }

    async fn grid_children(&self, node: &OwnedObjectPath) -> LookupResult<Vec<OwnedObjectPath>> {
        let children: Vec<ObjectRef> = call(
            &self.bus,
            &self.application,
            node.as_str(),
            ACCESSIBLE,
            "GetChildren",
            &(),
        )
        .await
        .map_err(|_| TREE_ERROR)?;
        if children.len() > MAX_COLLECTION_NODES as usize {
            return Err(LIMIT_ERROR);
        }
        children
            .into_iter()
            .map(|(owner, path)| {
                (owner == self.application && !matches!(path.as_str(), NULL | ROOT))
                    .then_some(path)
                    .ok_or(GRID_ERROR)
            })
            .collect()
    }

    async fn visible_cells(
        &self,
        group: &OwnedObjectPath,
        viewport: Geometry,
        monitor: Geometry,
    ) -> LookupResult<HashMap<OwnedObjectPath, GridCell>> {
        let mut cells = HashMap::new();
        for row in self.grid_children(group).await? {
            let (role, state) = self.role_and_state(row.as_str()).await?;
            if role != TABLE_ROW {
                return Err(GRID_ERROR);
            }
            if !state.is_showing() {
                if is_onscreen(self.extents(row.as_str(), SCREEN).await?, viewport, monitor) {
                    return Err(GRID_ERROR);
                }
                continue;
            }
            for cell in self.grid_children(&row).await? {
                let (role, state) = self.role_and_state(cell.as_str()).await?;
                if role != TABLE_CELL {
                    return Err(GRID_ERROR);
                }
                let rect = self.extents(cell.as_str(), SCREEN).await?;
                if state.is_showing() && (rect.width <= 0 || rect.height <= 0) {
                    return Err(THUMBNAIL_ERROR);
                }
                if is_onscreen(rect, viewport, monitor) {
                    if !state.is_showing()
                        || cells
                            .insert(
                                cell,
                                GridCell {
                                    row: row.clone(),
                                    bounds: rect,
                                },
                            )
                            .is_some()
                    {
                        return Err(GRID_ERROR);
                    }
                    if cells.len() > MAX_ONSCREEN_IMAGES {
                        return Err(LIMIT_ERROR);
                    }
                }
            }
        }
        Ok(cells)
    }

    async fn grid_direction(&self, group: &OwnedObjectPath) -> Option<Direction> {
        let attributes: HashMap<String, String> = call(
            &self.bus,
            &self.application,
            group.as_str(),
            TEXT,
            "GetDefaultAttributes",
            &(),
        )
        .await
        .ok()?;
        match attributes.get("direction")?.as_str() {
            "ltr" => Some(Direction::LeftToRight),
            "rtl" => Some(Direction::RightToLeft),
            _ => None,
        }
    }
}

fn image_collection_name(name: &str, requested: Option<&str>) -> bool {
    if let Some(requested) = requested {
        return name == requested;
    }
    // An icon-only settings grid can have the same cell structure as an image gallery.
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "image results"
            | "image search results"
            | "images"
            | "image gallery"
            | "photo gallery"
            | "photos"
    )
}

fn place_in_cells(
    cells: &HashMap<OwnedObjectPath, GridCell>,
    candidates: Vec<Thumbnail>,
) -> LookupResult<Vec<(GridCell, Thumbnail)>> {
    let mut accounted = HashSet::new();
    let mut positioned = Vec::new();
    for tile in candidates {
        let mut current = &tile.control;
        let cell = loop {
            if let Some(cell) = cells.get(current) {
                if !contains(cell.bounds, tile.screen) || !accounted.insert(current.clone()) {
                    return Err(THUMBNAIL_ERROR);
                }
                break cell.clone();
            }
            current = tile.parents.get(current).ok_or(THUMBNAIL_ERROR)?;
        };
        positioned.push((cell, tile));
    }
    if accounted.len() != cells.len() {
        return Err(THUMBNAIL_ERROR);
    }
    Ok(positioned)
}

fn right(rect: Geometry) -> i64 {
    i64::from(rect.x) + i64::from(rect.width)
}

fn bottom(rect: Geometry) -> i64 {
    i64::from(rect.y) + i64::from(rect.height)
}

fn contains(area: Geometry, rect: Geometry) -> bool {
    rect.x >= area.x
        && rect.y >= area.y
        && right(rect) <= right(area)
        && bottom(rect) <= bottom(area)
}

fn intersects(first: Geometry, second: Geometry) -> bool {
    i64::from(first.x) < right(second)
        && i64::from(second.x) < right(first)
        && i64::from(first.y) < bottom(second)
        && i64::from(second.y) < bottom(first)
}

fn is_onscreen(screen: Geometry, viewport: Geometry, monitor: Geometry) -> bool {
    screen.width > 0
        && screen.height > 0
        && intersects(screen, viewport)
        && intersects(screen, monitor)
}

fn deduplicate(candidates: &mut Vec<Thumbnail>) -> LookupResult<()> {
    let mut wrappers = HashMap::new();
    let mut overlapping_wrapper = false;
    candidates.retain(|tile| {
        if let Some(bounds) = wrappers.insert(tile.control.clone(), tile.screen) {
            overlapping_wrapper |= bounds != tile.screen;
            false
        } else {
            true
        }
    });
    if overlapping_wrapper {
        return Err(ORDER_ERROR);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    LeftToRight,
    RightToLeft,
}

fn order(
    candidates: Vec<(GridCell, Thumbnail)>,
    direction: Option<Direction>,
) -> LookupResult<Vec<Thumbnail>> {
    let mut by_row = HashMap::<OwnedObjectPath, Vec<(Geometry, Thumbnail)>>::new();
    for (cell, tile) in candidates {
        by_row
            .entry(cell.row)
            .or_default()
            .push((cell.bounds, tile));
    }
    let mut rows: Vec<_> = by_row
        .into_values()
        .map(|row| {
            let top = row.iter().map(|(rect, _)| i64::from(rect.y)).min().unwrap();
            let bottom = row.iter().map(|(rect, _)| bottom(*rect)).max().unwrap();
            (top, bottom, row)
        })
        .collect();
    rows.sort_by_key(|(top, _, _)| *top);
    if rows.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err(ORDER_ERROR);
    }
    let mut ranked = Vec::new();
    for (_, _, mut row) in rows {
        if row.len() > 1 {
            let direction = direction.ok_or(ORDER_ERROR)?;
            row.sort_by_key(|(rect, _)| rect.x);
            if row
                .windows(2)
                .any(|pair| right(pair[0].0) > i64::from(pair[1].0.x))
            {
                return Err(ORDER_ERROR);
            }
            if direction == Direction::RightToLeft {
                row.reverse();
            }
        }
        ranked.extend(row.into_iter().map(|(_, tile)| tile));
    }
    Ok(ranked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile(id: &str, x: i32, y: i32) -> Thumbnail {
        Thumbnail {
            image: OwnedObjectPath::try_from(format!("/image_{id}")).unwrap(),
            control: OwnedObjectPath::try_from(format!("/control_{id}")).unwrap(),
            parents: HashMap::new(),
            role: "link",
            state: StateSet(1 << SENSITIVE),
            screen: Geometry {
                x,
                y,
                width: 100,
                height: 80,
            },
        }
    }

    fn fixture_cells(candidates: Vec<Thumbnail>) -> Vec<(GridCell, Thumbnail)> {
        candidates
            .into_iter()
            .map(|tile| {
                let row =
                    OwnedObjectPath::try_from(format!("/row_{}", tile.screen.y / 100)).unwrap();
                (
                    GridCell {
                        row,
                        bounds: tile.screen,
                    },
                    tile,
                )
            })
            .collect()
    }

    fn ordered_paths(candidates: Vec<Thumbnail>, direction: Option<Direction>) -> Vec<String> {
        order(fixture_cells(candidates), direction)
            .unwrap()
            .iter()
            .map(|tile| tile.image.to_string())
            .collect()
    }

    #[test]
    fn thumbnail_rank_follows_rows_and_direction() {
        let candidates = || {
            vec![
                tile("bottom_left", 0, 100),
                tile("top_middle", 110, 1),
                tile("top_left", 0, 4),
                tile("top_right", 220, 0),
            ]
        };
        assert_eq!(
            ordered_paths(candidates(), Some(Direction::LeftToRight)),
            [
                "/image_top_left",
                "/image_top_middle",
                "/image_top_right",
                "/image_bottom_left"
            ]
        );
        assert_eq!(
            ordered_paths(candidates(), Some(Direction::RightToLeft)),
            [
                "/image_top_right",
                "/image_top_middle",
                "/image_top_left",
                "/image_bottom_left"
            ]
        );
        assert!(order(fixture_cells(candidates()), None).is_err());
    }

    #[test]
    fn canonical_order_is_not_reading_direction() {
        let candidates = || vec![tile("right", 110, 0), tile("left", 0, 0)];
        assert!(order(fixture_cells(candidates()), None).is_err());
        assert_eq!(
            ordered_paths(candidates(), Some(Direction::LeftToRight)),
            ["/image_left", "/image_right"]
        );
        assert_eq!(
            ordered_paths(candidates(), Some(Direction::RightToLeft)),
            ["/image_right", "/image_left"]
        );
        assert_eq!(
            ordered_paths(vec![tile("bottom", 0, 100), tile("top", 0, 0)], None),
            ["/image_top", "/image_bottom"]
        );
    }

    #[test]
    fn thumbnail_wrappers_and_ambiguous_positions() {
        let first = tile("first", 0, 0);
        let mut duplicate = tile("duplicate", 0, 0);
        duplicate.control = first.control.clone();
        let mut duplicates = vec![first, duplicate];
        deduplicate(&mut duplicates).unwrap();
        assert_eq!(duplicates.len(), 1);

        let first = tile("first", 0, 0);
        let mut ambiguous = tile("different", 110, 0);
        ambiguous.control = first.control.clone();
        assert!(deduplicate(&mut vec![first, ambiguous]).is_err());
        assert!(
            order(
                fixture_cells(vec![tile("first", 0, 0), tile("overlay", 50, 0)]),
                Some(Direction::LeftToRight)
            )
            .is_err()
        );
        assert!(
            order(
                fixture_cells(vec![tile("first", 0, 0), tile("staggered", 110, 35)]),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn explicit_image_collection_names() {
        assert!(image_collection_name(" Image Search Results ", None));
        assert!(!image_collection_name("Settings", None));
        assert!(!image_collection_name("Image settings", None));
        assert!(!image_collection_name("", None));
        assert!(image_collection_name("写真一覧", Some("写真一覧")));
        assert!(!image_collection_name("写真一覧", None));
        assert!(!image_collection_name("Images", Some("写真一覧")));
    }

    #[test]
    fn cell_ancestry_ranks_unequal_centered_thumbnails_and_requires_complete_coverage() {
        let row = OwnedObjectPath::try_from("/row").unwrap();
        let cell = |index| OwnedObjectPath::try_from(format!("/cell_{index}")).unwrap();
        let cells = (0..2)
            .map(|i| {
                (
                    cell(i),
                    GridCell {
                        row: row.clone(),
                        bounds: Geometry {
                            x: 110 * i,
                            y: 0,
                            width: 100,
                            height: 100,
                        },
                    },
                )
            })
            .collect();
        let tiles = || {
            let mut left = tile("left", 0, 0);
            left.screen.height = 100;
            let mut right = tile("right", 110, 20);
            right.screen.height = 60;
            left.parents.insert(left.control.clone(), cell(0));
            right.parents.insert(right.control.clone(), cell(1));
            vec![right, left]
        };
        let positioned = place_in_cells(&cells, tiles()).unwrap();
        let ranked = order(positioned, Some(Direction::LeftToRight)).unwrap();
        assert_eq!(ranked[0].image.as_str(), "/image_left");
        let mut incomplete = tiles();
        incomplete.pop();
        assert!(place_in_cells(&cells, incomplete).is_err());
        let mut duplicated = tiles();
        let mut extra = tile("extra", 0, 0);
        extra.parents.insert(extra.control.clone(), cell(0));
        duplicated.push(extra);
        assert!(place_in_cells(&cells, duplicated).is_err());
    }

    #[test]
    fn completely_off_display_thumbnails_are_out_of_scope() {
        let scope = AccessibilityScope {
            xid: 1,
            focus: 1,
            pid: 1,
            window: Geometry {
                x: 0,
                y: 0,
                width: 360,
                height: 320,
            },
            monitor: Geometry {
                x: 0,
                y: 0,
                width: 300,
                height: 300,
            },
            content: None,
            frame: None,
            title: None,
            wm_frame: None,
        };
        let edge = tile("screen_edge", 290, 0).screen;
        assert!(is_onscreen(edge, scope.window, scope.monitor));
        assert!(shared_bounds(edge, &scope).is_none());
        assert!(!is_onscreen(
            tile("too_far_right", 300, 0).screen,
            scope.window,
            scope.monitor
        ));
        assert!(!is_onscreen(
            tile("below_fold", 0, 320).screen,
            scope.window,
            scope.monitor
        ));
    }
}
