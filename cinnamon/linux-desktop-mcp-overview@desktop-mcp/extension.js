const {Atk, Clutter, Gio, GLib} = imports.gi;
const AppletManager = imports.ui.appletManager;
const Main = imports.ui.main;
const Gettext = imports.gettext;

const BUS_NAME = "org.linuxdesktopmcp.CinnamonOverview1";
const BUS_PATH = "/org/linuxdesktopmcp/CinnamonOverview1";
const DESCRIPTION = '<node><interface name="' + BUS_NAME + '"><method name="Inspect">' +
    '<arg direction="in" type="(iiii)" name="display"/>' +
    '<arg direction="out" type="s" name="overview"/>' +
    '</method></interface></node>';
const MAX_ITEMS = 32;
const MAX_ACTORS = 160;

let service, owner, epoch, actors, serial;

function label(text) {
    return typeof text === "string" && text.length <= 120 && !/[\x00-\x1f\x7f]/.test(text)
        ? text.trim() : "";
}

function contains(parent, child) {
    for (let depth = 0; child && depth < 32; depth++, child = child.get_parent()) {
        if (parent === child)
            return true;
    }
    return false;
}

function stageBounds(actor, display) {
    if (!actor || !actor.is_mapped() || !actor.get_paint_opacity() ||
        actor.get_stage() !== global.stage)
        return null;
    const pos = actor.get_transformed_position();
    const size = actor.get_transformed_size();
    if (![...pos, ...size].every(Number.isFinite))
        return null;
    const x = Math.ceil(pos[0]);
    const y = Math.ceil(pos[1]);
    const width = Math.floor(pos[0] + size[0]) - x;
    const height = Math.floor(pos[1] + size[1]) - y;
    const [left, top, w, h] = display;
    if (width < 2 || height < 2 || x < left || y < top ||
        x + width > left + w || y + height > top + h)
        return null;
    return [x, y, width, height];
}

function visibleBounds(actor, display, icon) {
    const bounds = stageBounds(actor, display);
    if (!bounds || !actor.reactive)
        return null;
    const [x, y, width, height] = bounds;
    const centerX = x + Math.floor(width / 2);
    const centerY = y + Math.floor(height / 2);
    const drawn = global.stage.get_actor_at_pos(Clutter.PickMode.ALL, centerX, centerY);
    const hit = global.stage.get_actor_at_pos(Clutter.PickMode.REACTIVE, centerX, centerY);
    // The paint pick checks foreground overlap, including non-reactive actors.
    // The input pick must return the actual intended handler.
    const intendedHit = hit === actor || (hit && hit === icon && contains(actor, icon));
    return contains(actor, drawn) && intendedHit ? bounds : null;
}

function addItem(result, display, actor, name, role, windows = [], subject = "", icon = null, appName = null) {
    name = label(name);
    if (!name || result.items.length >= MAX_ITEMS) {
        result.partial = true;
        return;
    }
    const bounds = visibleBounds(actor, display, icon);
    if (!bounds)
        return;
    if (!actors.has(actor))
        actors.set(actor, String(serial++));
    const monitor = Main.layoutManager.monitors.findIndex(m => [m.x, m.y, m.width, m.height]
        .every((value, i) => value === display[i]));
    if (windows.length > MAX_ITEMS || windows.some(window => window.get_monitor() !== monitor)) {
        result.partial = true;
        return;
    }
    const xids = windows.map(window => window.get_xwindow()).sort((a, b) => a - b);
    if (xids.some(xid => !Number.isInteger(xid) || xid <= 0)) {
        result.partial = true;
        return;
    }
    result.items.push({
        id: actors.get(actor),
        name,
        role,
        bounds,
        subject: String(subject).slice(0, 240),
        app_name: role.startsWith("taskbar_") ? label(appName) || name : null,
        xids,
        minimized: windows.length === 1 && windows[0].minimized,
    });
}

function panelApplet(applet, display, result, visit) {
    const panel = applet.panel || applet._panel;
    const monitor = panel && Main.layoutManager.monitors[panel.monitorIndex];
    if (!monitor || ![monitor.x, monitor.y, monitor.width, monitor.height]
        .every((value, i) => value === display[i]))
        return;
    visit(result, display, applet);
}

function menuItems(result, display, applet) {
    addItem(result, display, applet.actor, Gettext.dgettext("cinnamon", "Menu"), "button", [],
        applet.menu && applet.menu.isOpen ? "open" : "closed", applet._applet_icon);
    if (!applet.menu || !applet.menu.isOpen)
        return;
    const pending = [applet.menu.actor];
    let visited = 0;
    for (let offset = 0; offset < pending.length; offset++) {
        const actor = pending[offset];
        if (++visited > MAX_ACTORS || result.items.length >= MAX_ITEMS) {
            result.partial = true;
            return;
        }
        if (!actor || !actor.is_mapped())
            continue;
        const accessible = actor.reactive && actor.get_accessible ? actor.get_accessible() : null;
        if (accessible) {
            const role = accessible.get_role();
            if (role === Atk.Role.MENU_ITEM || role === Atk.Role.PUSH_BUTTON) {
                const name = Atk.Object.prototype.get_name.call(accessible);
                addItem(result, display, actor, name, "menu_item");
                continue;
            }
        }
        const children = actor.get_children();
        if (pending.length + children.length > MAX_ACTORS) {
            result.partial = true;
            pending.push(...children.slice(0, MAX_ACTORS - pending.length));
        } else {
            pending.push(...children);
        }
    }
}

function windowList(result, display, applet) {
    if (!Array.isArray(applet._windows)) {
        result.partial = true;
        return;
    }
    for (const item of applet._windows.slice(0, MAX_ACTORS)) {
        if (item && item.app && item.metaWindow)
            addItem(result, display, item.actor, item.app.get_name(), "taskbar_item", [item.metaWindow],
                item.app.get_id());
        else
            result.partial = true;
    }
    if (applet._windows.length > MAX_ACTORS)
        result.partial = true;
}

function fullyPainted(actor, bounds, display) {
    const [x, y, width, height] = bounds;
    let checked = 0;
    for (let current = actor; current !== global.stage;) {
        const parent = current.get_parent();
        if (!parent || typeof current.has_clip !== "boolean" || current.has_clip)
            return false;
        if (current.get_clip_to_allocation()) {
            const clip = stageBounds(current, display);
            if (!clip || x < clip[0] || y < clip[1] ||
                x + width > clip[0] + clip[2] || y + height > clip[1] + clip[3])
                return false;
        }
        // Cinnamon paints upper siblings after lower siblings and their
        // children. Use each complete paint box, including shadow effects.
        for (let above = current.get_next_sibling(); above; above = above.get_next_sibling()) {
            if (++checked > MAX_ACTORS)
                return false;
            if (!above.is_mapped() || !above.get_paint_opacity())
                continue;
            const [known, box] = above.get_paint_box();
            if (!known || !box || ![box.x1, box.y1, box.x2, box.y2].every(Number.isFinite) ||
                (box.x1 < x + width && box.x2 > x && box.y1 < y + height && box.y2 > y))
                return false;
        }
        if (++checked > MAX_ACTORS)
            return false;
        current = parent;
    }
    const drawn = global.stage.get_actor_at_pos(Clutter.PickMode.ALL,
        x + Math.floor(width / 2), y + Math.floor(height / 2));
    return contains(actor, drawn);
}

function thumbnailLabel(thumbnail, display, appName) {
    const title = thumbnail.labelContainer && thumbnail.labelContainer.child;
    const bounds = stageBounds(title, display);
    if (!bounds)
        return appName;
    try {
        const text = title.get_clutter_text();
        const layout = text && text.get_layout();
        if (layout && !layout.is_ellipsized() && fullyPainted(title, bounds, display))
            return label(title.get_text()) || appName;
    } catch (_error) {
        // An unavailable paint query cannot establish full title visibility.
    }
    return appName;
}

function groupedThumbnails(result, display, group, windows) {
    const menu = group.hoverMenu;
    if (windows.length < 2 || !menu || !menu.isOpen || !Array.isArray(menu.appThumbnails))
        return;
    const app = group.groupState.app;
    for (const thumbnail of menu.appThumbnails.slice(0, MAX_ITEMS)) {
        const window = thumbnail && thumbnail.metaWindow;
        if (!window || !windows.includes(window) || thumbnail.stopClick) {
            result.partial = true;
            continue;
        }
        // Only the thumbnail's own reactive actor can activate its window.
        // The separate close button will fail the center input pick.
        addItem(result, display, thumbnail.actor, thumbnailLabel(thumbnail, display, app.get_name()),
            "taskbar_window", [window], app.get_id(), null, app.get_name());
    }
}

function groupedWindowList(result, display, applet) {
    const workspace = applet.getCurrentWorkspace && applet.getCurrentWorkspace();
    if (!workspace || !Array.isArray(workspace.appGroups)) {
        result.partial = true;
        return;
    }
    for (const group of workspace.appGroups.slice(0, MAX_ACTORS)) {
        if (!group || !group.groupState || !group.groupState.app)
            continue;
        const windows = group.groupState.metaWindows;
        if (!Array.isArray(windows) || applet.state.settings.leftClickAction === 1) {
            result.partial = true;
            continue;
        }
        addItem(result, display, group.actor, group.groupState.app.get_name(),
            windows.length > 1 ? "taskbar_group" : "taskbar_item", windows, group.groupState.app.get_id());
        groupedThumbnails(result, display, group, windows);
    }
    if (workspace.appGroups.length > MAX_ACTORS)
        result.partial = true;
}

function inspect(display) {
    const result = {epoch, partial: false, items: []};
    if (!Main.layoutManager.monitors.some(m => [m.x, m.y, m.width, m.height]
        .every((value, i) => value === display[i])))
        return JSON.stringify({...result, partial: true});
    if (Main.panelManager.panels.every(panel => !panel || panel._hidden))
        return JSON.stringify({...result, partial: true});
    for (const [uuid, visit] of [
        ["menu@cinnamon.org", menuItems],
        ["window-list@cinnamon.org", windowList],
        ["grouped-window-list@cinnamon.org", groupedWindowList],
    ]) {
        try {
            const applets = AppletManager.getRunningInstancesForUuid(uuid);
            for (const applet of applets.slice(0, MAX_ITEMS))
                panelApplet(applet, display, result, visit);
        } catch (_error) {
            result.partial = true;
        }
    }
    // Other applet types are outside this bounded inventory.
    result.partial = true;
    return JSON.stringify(result);
}

function init() {
}

function enable() {
    actors = new WeakMap();
    serial = 0;
    epoch = GLib.uuid_string_random();
    const implementation = { Inspect: inspect };
    service = Gio.DBusExportedObject.wrapJSObject(DESCRIPTION, implementation);
    service.export(Gio.DBus.session, BUS_PATH);
    owner = Gio.bus_own_name_on_connection(Gio.DBus.session, BUS_NAME, Gio.BusNameOwnerFlags.NONE,
        null, null);
}

function disable() {
    if (owner)
        Gio.bus_unown_name(owner);
    if (service)
        service.unexport();
    owner = service = actors = null;
}
