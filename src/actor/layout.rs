// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Defines the [`LayoutManager`] actor.

use std::sync::Arc;
use std::time::Instant;

use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use redact::Secret;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, warn};

use crate::collections::{BTreeExt, BTreeSet, HashMap, HashSet};
use crate::config::{Config, NewWindowPlacement, ScrollConfig, WindowRule, WindowRuleConditions};
use crate::model::scratchpad::{
    FractionalRect, PendingShowId, ScratchpadAction, ScratchpadWindowState, Scratchpads,
};
use crate::model::scroll_viewport::{ScrollPhase, ScrollState, ViewportState, dominant_axis};
use crate::model::{
    ContainerKind, Direction, LayoutId, LayoutKind, LayoutTree, NodeId, Orientation,
    SpaceLayoutMapping,
};
use crate::sys::app::pid_t;
use crate::sys::geometry::{CGRectDef, CGRectExt, CGSizeExt};
use crate::sys::screen::SpaceId;
use crate::sys::window_server::WindowId;

#[allow(dead_code)]
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum LayoutCommand {
    NextLayout,
    PrevLayout,
    MoveFocus(#[serde(rename = "direction")] Direction),
    Ascend,
    Descend,
    MoveNode(Direction),
    Split(Orientation),
    ToggleOrientation,
    Group(Orientation),
    Ungroup,
    Balance,
    ToggleFocusFloating,
    ToggleWindowFloating,
    ToggleFullscreen,
    Resize {
        /// The edge to move. Omit to resize along whichever axis the
        /// container lays its children out on.
        #[serde(rename = "direction", default)]
        direction: Option<Direction>,
        #[serde(default = "default_resize_percent")]
        percent: f64,
    },
    CycleColumnWidth,
    ChangeLayoutKind,
    ToggleColumnTabbed,
    FocusNext,
    FocusPrev,
}

fn default_resize_percent() -> f64 {
    5.0
}

#[derive(Debug, Clone, PartialEq)]
pub enum LayoutEvent {
    /// Used during restoration to make sure we don't retain windows for
    /// terminated apps.
    AppsRunningUpdated(HashSet<pid_t>),
    AppClosed(pid_t),
    /// Updates the set of windows for a given app and space.
    WindowsOnScreenUpdated(SpaceId, pid_t, Vec<(WindowId, LayoutWindowInfo)>),
    /// Windows that may be scratchpad windows, the preferred one first,
    /// including windows on spaces that are not managed. Registers the ones
    /// that match a scratchpad rule without changing any layout.
    ScratchpadCandidates(Vec<(WindowId, LayoutWindowInfo)>),
    WindowAdded(SpaceId, WindowId, LayoutWindowInfo),
    WindowRemoved(WindowId),
    WindowSpaceChanged {
        wid: WindowId,
        added: Option<SpaceId>,
        removed: Option<SpaceId>,
        info: LayoutWindowInfo,
    },
    WindowFocused(Vec<SpaceId>, WindowId, bool),
    WindowResized {
        wid: WindowId,
        old_frame: CGRect,
        new_frame: CGRect,
        screens: Vec<(SpaceId, CGRect)>,
    },
    /// A user- or app-originated frame change. Floating windows retain this
    /// frame for their next tiled-to-floating transition.
    WindowFrameChanged {
        wid: WindowId,
        frame: CGRect,
    },
    SpaceExposed(SpaceId, CGSize),
    /// On the bar of a group on `space_id`, the tab showing `tab` was dragged to
    /// the position of the tab showing `onto`.
    GroupTabMoved {
        space_id: SpaceId,
        tab: WindowId,
        onto: WindowId,
    },
    MouseMovedOverWindow {
        over: (SpaceId, WindowId),
        current_main: Option<(SpaceId, WindowId)>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct LayoutWindowInfo {
    /// Frame reported before Glide first tiles this window.
    pub frame: CGRect,
    pub bundle_id: Option<String>,
    pub app_name: Option<String>,
    pub title: Option<Secret<String>>,
    pub layer: Option<i32>,
    pub is_standard: bool,
    pub is_resizable: bool,
    pub ax_role: String,
    pub ax_subrole: Option<String>,
}

#[must_use]
#[derive(Debug, Clone, Default)]
pub struct EventResponse {
    /// One-shot frame targets for transitions such as restoring a floating
    /// window. The reactor merges these into its next animation.
    pub frame_overrides: Vec<(WindowId, CGRect)>,
    /// Windows to raise quietly. No WindowFocused events will be created for
    /// these.
    pub raise_windows: Vec<WindowId>,
    /// Window to focus. This window will be raised after the windows in
    /// raise_windows and a WindowFocused event will be generated.
    pub focus_window: Option<WindowId>,
}

impl EventResponse {
    pub fn coalesce(mut self, other: Self) -> Self {
        self.frame_overrides.extend(other.frame_overrides);
        self.raise_windows.extend(other.raise_windows);
        match (self.focus_window, other.focus_window) {
            (Some(focus_window), Some(other_focus)) => {
                self.focus_window = Some(focus_window);
                self.raise_windows.push(other_focus);
            }
            (None, Some(other_focus)) => {
                self.focus_window = Some(other_focus);
            }
            _ => {}
        }
        self
    }
}

impl LayoutCommand {
    fn modifies_layout(&self) -> bool {
        use LayoutCommand::*;
        match self {
            MoveNode(_)
            | ToggleOrientation
            | Group(_)
            | Ungroup
            | Balance
            | Resize { .. }
            | CycleColumnWidth
            | ToggleColumnTabbed => true,

            NextLayout | PrevLayout | MoveFocus(_) | Ascend | Descend | Split(_)
            | ToggleFocusFloating | ToggleWindowFloating | ToggleFullscreen | ChangeLayoutKind
            | FocusNext | FocusPrev => false,
        }
    }
}

struct InteractiveScrollMove {
    layout_id: LayoutId,
    window_id: WindowId,
    window_node: NodeId,
    start_mouse: CGPoint,
    drag_active: bool,
}

const RESIZE_EDGE_THRESHOLD: f64 = 8.0;
const MOVE_DRAG_THRESHOLD: f64 = 10.0;
/// Trackpad finger travel, in point deltas, that moves one column at the
/// reference sensitivity. It does not depend on the screen width because the
/// trackpad is the same size on every screen.
const TRACKPAD_SWIPE_PT: f64 = 40.0;
/// `scroll_sensitivity` at which a trackpad swipe of `TRACKPAD_SWIPE_PT`
/// moves one column; the default in `glide.default.toml`.
const CONTINUOUS_SCROLL_REFERENCE_SENSITIVITY: f64 = 20.0;

/// Actor that manages the layouts for each space.
///
/// The LayoutManager is the event-driven layer that sits between the Reactor
/// and the LayoutTree model. This actor receives commands and (cleaned up)
/// events from the Reactor, converts them into LayoutTree operations, and
/// calculates the desired position and size of each window. It also manages
/// floating windows.
///
/// LayoutManager keeps a different layout for each screen size a space is used
/// on. See [`SpaceLayoutInfo`] for more details.
//
// TODO: LayoutManager has too many roles. Consider splitting into a few layers:
//
// * Restoration and new/removed windows/apps.
//   * Convert WindowsOnScreenUpdated events into adds/removes.
// * (Virtual workspaces could go around here.)
// * Floating/tiling split.
// * Tiling layout selection (manual and automatic based on size).
// * Tiling layout-specific commands.
//
// If glide core had a true public API I'd expect it to go after the restoration
// or virtual workspaces layer.
#[derive(Serialize, Deserialize)]
pub struct LayoutManager {
    tree: LayoutTree,
    layout_mapping: HashMap<SpaceId, SpaceLayoutMapping>,
    floating_windows: BTreeSet<WindowId>,
    /// The last user-controlled frame for each floating window. This is kept
    /// after a window is tiled so toggling it back to floating can restore it.
    #[serde(default)]
    floating_restore_frames: HashMap<WindowId, FloatingRestoreFrame>,
    #[serde(skip)]
    active_floating_windows: ActiveFloatingWindows,
    #[serde(skip)]
    focused_window: Option<WindowId>,
    /// Last window focused in floating mode.
    #[serde(skip)]
    // TODO: We should keep a stack for each space.
    last_floating_focus: Option<WindowId>,
    #[serde(skip)]
    viewports: HashMap<LayoutId, ViewportState>,
    #[serde(skip)]
    default_layout_kind: LayoutKind,
    #[serde(skip)]
    scroll_cfg: ScrollConfig,
    #[serde(skip)]
    scroll_enabled: bool,
    #[serde(skip)]
    window_rules: Vec<WindowRule>,
    #[serde(skip)]
    scratchpads: Scratchpads,
    /// Scratchpad windows that were registered while a show was pending, in
    /// registration order. The Reactor takes them after every event.
    #[serde(skip)]
    scratchpads_to_show: Vec<WindowId>,
    #[serde(skip)]
    interactive_move: Option<InteractiveScrollMove>,
    #[serde(skip, default = "default_config")]
    config: Arc<Config>,
    /// Incremented whenever serialized state may have changed.
    #[serde(skip)]
    generation: u64,
}

#[derive(Serialize, Deserialize)]
struct FloatingRestoreFrame {
    #[serde(with = "CGRectDef")]
    frame: CGRect,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum WindowClass {
    Untracked,
    FloatByDefault,
    Regular,
}

/// Returns true if every specified condition of `rule` matches the window. A
/// rule with no conditions matches every window.
fn window_rule_matches(conditions: &WindowRuleConditions, info: &LayoutWindowInfo) -> bool {
    let title = info.title.as_ref().map(|t| t.expose_secret().as_str());
    let eq = |pattern: Option<&str>, value: Option<&str>| {
        pattern.map_or(true, |p| value.is_some_and(|v| v.eq_ignore_ascii_case(p)))
    };
    let contains = |needle: Option<&str>, haystack: Option<&str>| {
        needle.map_or(true, |n| {
            haystack.is_some_and(|v| v.to_lowercase().contains(&n.to_lowercase()))
        })
    };
    let matches = |re: Option<&regex::Regex>, value: Option<&str>| {
        re.map_or(true, |re| value.is_some_and(|v| re.is_match(v)))
    };
    eq(conditions.app_id.as_deref(), info.bundle_id.as_deref())
        && contains(conditions.app_name.as_deref(), info.app_name.as_deref())
        && matches(conditions.title_regex.as_deref(), title)
        && contains(conditions.title_substring.as_deref(), title)
        && eq(conditions.ax_role.as_deref(), Some(info.ax_role.as_str()))
        && eq(conditions.ax_subrole.as_deref(), info.ax_subrole.as_deref())
}

/// The scratchpad name and frame of the first rule matching the window, if that
/// rule has a scratchpad.
fn scratchpad_rule<'a>(
    rules: &'a [WindowRule],
    info: &LayoutWindowInfo,
) -> Option<(&'a str, FractionalRect)> {
    let rule = rules.iter().find(|rule| window_rule_matches(&rule.conditions, info))?;
    Some((
        rule.scratchpad.as_deref()?,
        rule.frame.unwrap_or(FractionalRect::DEFAULT),
    ))
}

/// The desktop number of the first rule matching the window, if that rule has
/// a `space`. Only standard windows Glide tracks are moved, so dialogs and
/// panels stay with the window that opened them.
fn space_rule(rules: &[WindowRule], info: &LayoutWindowInfo) -> Option<u32> {
    if !info.is_standard || classify_window(rules, info) == WindowClass::Untracked {
        return None;
    }
    rules.iter().find(|rule| window_rule_matches(&rule.conditions, info))?.space
}

fn classify_window(rules: &[WindowRule], info: &LayoutWindowInfo) -> WindowClass {
    use LayoutWindowInfo as Info;

    // Phantom/non-window cases are handled first and can't be overridden by app
    // rules, since floating or tiling a window that doesn't really exist makes
    // no sense.
    match info {
        &Info { layer: Some(layer), .. } if layer != 0 => return WindowClass::Untracked,

        // Finder reports a nonstandard window that doesn't actually "exist".
        // In general windows with no layer info are suspect, since it means
        // we couldn't find a corresponding window server window, but we try
        // not to lean on this too much since it depends on a private API.
        Info {
            layer: None,
            is_standard: false,
            bundle_id: Some(bundle_id),
            ..
        } if bundle_id == "com.apple.finder" => return WindowClass::Untracked,

        // Firefox picture-in-picture windows sometimes get observed at layer 0
        // after they are created, even though the layer is later changed to 3.
        // We don't have an event source for the layer change so special case
        // them here. #154
        Info {
            title: Some(title),
            bundle_id: Some(bundle_id),
            ..
        } if bundle_id == "org.mozilla.firefox"
            && title.expose_secret() == "Picture-in-Picture" =>
        {
            return WindowClass::Untracked;
        }

        _ => {}
    }

    // The first matching user rule overrides the built-in heuristics below.
    // A rule with only `space` keeps the built-in heuristics.
    if let Some(rule) = rules.iter().find(|rule| window_rule_matches(&rule.conditions, info)) {
        match (&rule.scratchpad, rule.float) {
            (Some(_), _) | (_, Some(true)) => return WindowClass::FloatByDefault,
            (None, Some(false)) => return WindowClass::Regular,
            (None, None) => {}
        }
    }

    match info {
        Info { is_standard: false, .. } => WindowClass::FloatByDefault,
        Info { is_resizable: false, .. } => WindowClass::FloatByDefault,

        // Float system preferences windows, since they don't resize horiztonally.
        Info { bundle_id: Some(bundle_id), .. } if bundle_id == "com.apple.systempreferences" => {
            WindowClass::FloatByDefault
        }

        _ => WindowClass::Regular,
    }
}

fn default_config() -> Arc<Config> {
    Arc::new(Config::default())
}

impl LayoutManager {
    pub fn new(config: Arc<Config>) -> Self {
        LayoutManager {
            tree: LayoutTree::new(),
            layout_mapping: Default::default(),
            floating_windows: Default::default(),
            floating_restore_frames: Default::default(),
            active_floating_windows: Default::default(),
            focused_window: None,
            last_floating_focus: None,
            viewports: Default::default(),
            default_layout_kind: LayoutKind::default(),
            scroll_cfg: Config::default().settings.experimental.scroll.validated(),
            scroll_enabled: false,
            window_rules: Vec::new(),
            scratchpads: Scratchpads::default(),
            scratchpads_to_show: Vec::new(),
            interactive_move: None,
            generation: 0,
            config,
        }
    }

    pub fn set_config(&mut self, config: &Arc<Config>) {
        // TODO: read these through self.config instead of cloning them out
        self.config = config.clone();
        self.scroll_cfg = config.settings.experimental.scroll.clone().validated();
        self.scroll_enabled = self.scroll_cfg.enable;
        // Configs received over IPC skip `Config::load`, so validate here too.
        self.window_rules = config
            .window_rules
            .iter()
            .cloned()
            .enumerate()
            .filter_map(|(i, rule)| {
                rule.validated()
                    .inspect_err(|err| warn!("Ignoring window_rules[{i}]: {err}"))
                    .ok()
            })
            .collect();
        let names: BTreeSet<&str> =
            self.window_rules.iter().filter_map(|rule| rule.scratchpad.as_deref()).collect();
        self.scratchpads.retain_names(|name| names.contains(name));
        self.default_layout_kind = match (self.scroll_enabled, config.settings.default_layout_kind)
        {
            (false, LayoutKind::Scroll) => {
                warn!(
                    "Ignoring default_layout_kind=scroll because experimental.scroll.enable=false"
                );
                LayoutKind::Tree
            }
            (_, kind) => kind,
        };
        if !self.scroll_enabled {
            // Converting scroll layouts is the only way a config change
            // modifies serialized state.
            // TODO: Remove this if scroll layouts are removed.
            self.generation += 1;
            self.convert_active_scroll_layouts_to_tree();
        }
    }

    fn convert_active_scroll_layouts_to_tree(&mut self) {
        for space in self.layout_mapping.keys().copied().collect::<Vec<_>>() {
            self.ensure_layout_kind_allowed_for_space(space);
        }
    }

    fn ensure_layout_kind_allowed_for_space(&mut self, space: SpaceId) {
        if self.scroll_enabled {
            return;
        }
        let Some(layout) = self.try_layout(space) else { return };
        if !self.tree.is_scroll_layout(layout) {
            return;
        }
        debug!(
            ?space,
            "Converting scroll layout to tree because scroll gate is disabled"
        );
        let new_layout = Self::convert_layout_kind(
            &mut self.tree,
            &self.scroll_cfg,
            self.focused_window,
            layout,
            LayoutKind::Tree,
        );
        if let Some(mapping) = self.layout_mapping.get_mut(&space)
            && mapping.active_layout() == layout
        {
            mapping.replace_active_layout(new_layout);
        }
        self.viewports.remove(&layout);
    }

    fn convert_layout_kind(
        tree: &mut LayoutTree,
        scroll_cfg: &ScrollConfig,
        focused_window: Option<WindowId>,
        layout: LayoutId,
        new_kind: LayoutKind,
    ) -> LayoutId {
        if tree.layout_kind(layout) == new_kind {
            return layout;
        }

        let selected_window = tree.window_at(tree.selection(layout));
        let windows: Vec<WindowId> = tree
            .root(layout)
            .traverse_postorder(tree.map())
            .filter_map(|n| tree.window_at(n))
            .collect();

        let new_layout = match new_kind {
            LayoutKind::Tree => tree.create_layout(),
            LayoutKind::Scroll => tree.create_scroll_layout(),
        };

        let visible_columns = scroll_cfg.visible_columns;
        for wid in windows {
            tree.remove_window(wid);
            if new_kind == LayoutKind::Scroll {
                tree.add_window_to_scroll_column_with_visible(
                    new_layout,
                    wid,
                    true,
                    visible_columns,
                );
            } else {
                let sel = tree.selection(new_layout);
                tree.add_window_after(new_layout, sel, wid);
            }
        }

        if let Some(wid) = focused_window.or(selected_window)
            && let Some(node) = tree.window_node(new_layout, wid)
        {
            tree.select(node);
        }

        new_layout
    }

    fn change_layout_index_filtered(
        mapping: &mut SpaceLayoutMapping,
        tree: &LayoutTree,
        offset: i16,
        allow_scroll: bool,
    ) -> LayoutId {
        let layouts: Vec<_> = mapping.layouts().collect();
        let len = layouts.len();
        if len <= 1 {
            return mapping.active_layout();
        }
        let cur_idx = mapping.active_layout_index() as i16;
        for step in 1..=len {
            let idx = (cur_idx + offset * step as i16).rem_euclid(len as i16) as usize;
            let candidate = layouts[idx];
            if allow_scroll || !tree.is_scroll_layout(candidate) {
                mapping.select_layout(candidate);
                return candidate;
            }
        }
        mapping.active_layout()
    }

    pub fn debug_tree(&self, space: SpaceId) {
        self.debug_tree_desc(space, "", false);
    }

    pub fn debug_tree_desc(&self, space: SpaceId, desc: &'static str, print: bool) {
        macro_rules! log {
            ($print:expr, $($args:tt)*) => {
                if $print {
                    tracing::warn!($($args)*);
                } else {
                    tracing::debug!($($args)*);
                }
            };
        }
        if let Some(layout) = self.try_layout(space) {
            log!(print, "Tree {desc}\n{}", self.tree.draw_tree(layout).trim());
        } else {
            log!(print, "No layout for space {space:?}");
        }
        let floating = self.active_floating_windows.in_space(space).collect::<Vec<_>>();
        if !floating.is_empty() {
            log!(print, "Floating {floating:?}");
        }
    }

    pub fn handle_event(&mut self, event: LayoutEvent) -> EventResponse {
        debug!(?event);
        self.generation += 1;
        match event {
            LayoutEvent::SpaceExposed(space, size) => {
                self.debug_tree(space);
                let kind = self.default_layout_kind;
                let orientation = if size.height > size.width {
                    Orientation::Vertical
                } else {
                    Orientation::Horizontal
                };
                {
                    let mapping = self.layout_mapping.entry(space).or_insert_with(|| {
                        SpaceLayoutMapping::new(size, &mut self.tree, kind, orientation)
                    });
                    mapping.activate_size(size, &mut self.tree);
                }
                self.ensure_layout_kind_allowed_for_space(space);
                return EventResponse {
                    frame_overrides: vec![],
                    raise_windows: self.top_layer_windows(space),
                    focus_window: None,
                };
            }
            LayoutEvent::WindowsOnScreenUpdated(space, pid, windows) => {
                self.debug_tree(space);
                // The windows may already be in the layout if we restored a saved state, so
                // make sure not to duplicate or erase them here.
                for (wid, info) in &windows {
                    self.floating_restore_frames
                        .entry(*wid)
                        .or_insert(FloatingRestoreFrame { frame: info.frame });
                }
                let window_map = windows.iter().cloned().collect::<HashMap<_, _>>();
                self.last_floating_focus
                    .take_if(|f| f.pid == pid && !window_map.contains_key(f));
                let layout = self.layout(space);
                let floating_active = self.active_floating_windows.reset_app(space, pid);
                let mut add_floating = Vec::new();
                let mut new_windows = Vec::new();
                let tree_windows = windows
                    .iter()
                    .map(|(wid, _info)| *wid)
                    .filter(|wid| {
                        let floating = self.floating_windows.contains(wid);
                        if floating {
                            floating_active.insert(*wid);
                            return false;
                        }
                        if self.tree.window_node(layout, *wid).is_some() {
                            return true;
                        }
                        match classify_window(&self.window_rules, window_map.get(wid).unwrap()) {
                            WindowClass::Untracked => false,
                            WindowClass::FloatByDefault => {
                                add_floating.push(*wid);
                                false
                            }
                            WindowClass::Regular => {
                                if self.tree.is_scroll_layout(layout) {
                                    new_windows.push(*wid);
                                    false
                                } else {
                                    true
                                }
                            }
                        }
                    })
                    .collect();
                self.tree.set_windows_for_app(self.layout(space), pid, tree_windows);
                for wid in new_windows {
                    self.add_scroll_window(layout, wid);
                }
                for &wid in &add_floating {
                    self.add_floating_window(wid, Some(space));
                }
                for (wid, info) in &windows {
                    if self.floating_windows.contains(wid) {
                        self.register_scratchpad(*wid, info);
                    }
                }
            }
            LayoutEvent::ScratchpadCandidates(windows) => {
                for (wid, info) in &windows {
                    let floats = self.floating_windows.contains(wid)
                        || !self.tree.has_window(*wid)
                            && classify_window(&self.window_rules, info)
                                == WindowClass::FloatByDefault;
                    if floats {
                        self.register_scratchpad(*wid, info);
                    }
                }
            }
            LayoutEvent::AppsRunningUpdated(hash_set) => {
                self.tree.retain_apps(|pid| hash_set.contains(&pid));
                self.floating_restore_frames.retain(|wid, _| hash_set.contains(&wid.pid));
            }
            LayoutEvent::AppClosed(pid) => {
                self.scratchpads.remove_app(pid);
                self.scratchpads_to_show.retain(|wid| wid.pid != pid);
                self.tree.remove_windows_for_app(pid);
                self.floating_windows.remove_all_for_pid(pid);
                self.floating_restore_frames.retain(|wid, _| wid.pid != pid);
            }
            LayoutEvent::WindowAdded(space, wid, info) => {
                self.debug_tree(space);
                self.floating_restore_frames
                    .entry(wid)
                    .or_insert(FloatingRestoreFrame { frame: info.frame });
                match classify_window(&self.window_rules, &info) {
                    WindowClass::FloatByDefault => {
                        self.add_floating_window(wid, Some(space));
                        self.register_scratchpad(wid, &info);
                    }
                    WindowClass::Regular => {
                        let layout = self.layout(space);
                        if self.tree.is_scroll_layout(layout) {
                            self.add_scroll_window(layout, wid);
                        } else {
                            self.tree.add_window_after(layout, self.tree.selection(layout), wid);
                        }
                    }
                    WindowClass::Untracked => (),
                }
            }
            LayoutEvent::WindowRemoved(wid) => {
                self.scratchpads.remove_window(wid);
                self.scratchpads_to_show.retain(|w| *w != wid);
                self.cancel_interactive_state_for(wid);
                self.tree.remove_window(wid);
                self.floating_windows.remove(&wid);
                self.floating_restore_frames.remove(&wid);
            }
            LayoutEvent::WindowFrameChanged { wid, frame } => {
                if self.floating_windows.contains(&wid) {
                    self.floating_restore_frames.insert(wid, FloatingRestoreFrame { frame });
                }
            }
            LayoutEvent::WindowSpaceChanged { wid, added, removed, info } => {
                if self.floating_windows.contains(&wid) {
                    // Floating windows live outside the tree, tracked per space
                    // in active_floating_windows.
                    if let Some(added) = added {
                        self.add_floating_window(wid, Some(added));
                        self.register_scratchpad(wid, &info);
                    }
                    if let Some(removed) = removed {
                        self.active_floating_windows.remove(removed, wid);
                    }
                } else {
                    if let Some(added) = added {
                        let class = if self.tree.has_window(wid) {
                            // A window we already tile keeps its placement.
                            WindowClass::Regular
                        } else {
                            // We may not have seen this window before, which can
                            // happen if it was off screen before.
                            classify_window(&self.window_rules, &info)
                        };
                        match class {
                            WindowClass::Untracked => (),
                            WindowClass::FloatByDefault => {
                                self.add_floating_window(wid, Some(added));
                                self.register_scratchpad(wid, &info);
                            }
                            WindowClass::Regular => {
                                let layout = self.layout(added);
                                if self.tree.is_scroll_layout(layout) {
                                    self.add_scroll_window(layout, wid);
                                } else {
                                    self.tree.add_window_after(
                                        layout,
                                        self.tree.selection(layout),
                                        wid,
                                    );
                                }
                            }
                        }
                    }
                    if let Some(removed) = removed {
                        self.tree.remove_window_from(self.layout(removed), wid);
                    }
                }
            }
            LayoutEvent::WindowFocused(spaces, wid, requested) => {
                self.focused_window = Some(wid);
                if self.floating_windows.contains(&wid) {
                    if !self.scratchpads.is_scratchpad(wid) {
                        self.last_floating_focus = Some(wid);
                    }
                } else {
                    for space in &spaces {
                        self.clear_user_scrolling(*space);
                    }
                    for space in spaces {
                        let layout = self.layout(space);
                        let selection = self.tree.selection(layout);
                        if requested && self.tree.selected_window_under(selection) == Some(wid) {
                            continue;
                        }
                        if let Some(node) = self.tree.window_node(layout, wid) {
                            self.tree.select(node);
                        }
                    }
                }
            }
            LayoutEvent::WindowResized {
                wid,
                old_frame,
                new_frame,
                screens,
            } => {
                for (space, screen) in screens {
                    let layout = self.layout(space);
                    let Some(node) = self.tree.window_node(layout, wid) else {
                        continue;
                    };
                    if !screen.size.contains(old_frame.size)
                        || !screen.size.contains(new_frame.size)
                    {
                        // Ignore resizes involving sizes outside the normal
                        // screen bounds. This can happen for instance if the
                        // window becomes fullscreen at the system level.
                        debug!("Ignoring out-of-bounds resize");
                        continue;
                    }
                    if new_frame == screen {
                        // Usually this happens because the user double-clicked
                        // the title bar.
                        self.tree.set_fullscreen(node, true);
                    } else if self.tree.is_fullscreen(node) {
                        // Either the user double-clicked the window to restore
                        // it from full-size, or they are in an interactive
                        // resize. In both cases we should ignore the old_frame
                        // because it does not reflect the layout size in the
                        // tree (fullscreen overrides that). In the interactive
                        // case clearing the fullscreen bit will cause us to
                        // resize the window to our expected restore size, and
                        // the next resize event we see from the user will
                        // correctly use that as the old_frame.
                        self.tree.set_fullscreen(node, false);
                    } else {
                        // n.b.: old_frame should reflect the current size in
                        // the layout tree so it can be accurately updated.
                        self.tree.set_frame_from_resize(
                            node,
                            old_frame,
                            new_frame,
                            screen,
                            &self.config,
                        );
                    }
                }
            }
            LayoutEvent::GroupTabMoved { space_id, tab, onto } => {
                if let Some(mapping) = self.layout_mapping.get_mut(&space_id)
                    && self.tree.can_move_tab(mapping.active_layout(), tab, onto)
                {
                    let layout = mapping.prepare_modify(&mut self.tree);
                    self.tree.move_tab(layout, tab, onto);
                }
            }
            LayoutEvent::MouseMovedOverWindow {
                over: (new_space, new_wid),
                current_main,
            } => {
                if let Some((cur_space, cur_wid)) = current_main
                    // If either window isn't in the layout at all, ignore. Only
                    // follow the mouse between tiled windows.
                    && let Some(_) = self.tree.window_node(self.layout(cur_space), cur_wid)
                    && let Some(new_node) =
                        self.tree.window_node(self.layout(new_space), new_wid)
                    // Don't follow the mouse to windows that aren't visible
                    // according to the layout. This can happen if there are gaps
                    // between windows or the occluding windows have different
                    // border shapes.
                    && self.tree.is_visible(new_node)
                {
                    return EventResponse {
                        frame_overrides: vec![],
                        raise_windows: vec![],
                        focus_window: Some(new_wid),
                    };
                }
            }
        }
        EventResponse::default()
    }

    pub fn handle_command(
        &mut self,
        space: Option<SpaceId>,
        visible_spaces: &[SpaceId],
        command: LayoutCommand,
    ) -> EventResponse {
        self.generation += 1;
        if let Some(space) = space {
            let layout = self.layout(space);
            debug!("Tree:\n{}", self.tree.draw_tree(layout).trim());
            debug!(selection = ?self.tree.selection(layout));
        }
        let is_floating = self.is_floating();
        debug!(?self.floating_windows);
        debug!(?self.focused_window, ?self.last_floating_focus, ?is_floating);

        if !self.scroll_enabled
            && matches!(
                command,
                LayoutCommand::CycleColumnWidth
                    | LayoutCommand::ToggleColumnTabbed
                    | LayoutCommand::ChangeLayoutKind
            )
        {
            warn!("Ignoring {command:?} because scroll layout is disabled");
            return EventResponse::default();
        }

        // ToggleWindowFloating is the only command that works when the space is
        // disabled.
        if let LayoutCommand::ToggleWindowFloating = &command {
            let Some(wid) = self.focused_window else {
                return EventResponse::default();
            };
            if self.scratchpads.is_scratchpad(wid) {
                debug!(?wid, "Scratchpad windows always float");
                return EventResponse::default();
            }
            if is_floating {
                self.remove_floating_window(wid, space);
                self.last_floating_focus = None;
            } else {
                self.add_floating_window(wid, space);
                self.tree.remove_window(wid);
                self.last_floating_focus = Some(wid);
                return EventResponse {
                    frame_overrides: self
                        .floating_restore_frames
                        .get(&wid)
                        .map(|restore| vec![(wid, restore.frame)])
                        .unwrap_or_default(),
                    ..Default::default()
                };
            }
            return EventResponse::default();
        }

        let Some(space) = space else {
            return EventResponse::default();
        };
        let Some(mapping) = self.layout_mapping.get_mut(&space) else {
            error!(
                ?command, ?self.layout_mapping,
                "Could not find layout mapping for current space");
            return EventResponse::default();
        };
        if command.modifies_layout() {
            mapping.prepare_modify(&mut self.tree);
        }
        let layout = mapping.active_layout();

        if let LayoutCommand::ToggleFocusFloating = &command {
            if is_floating {
                let selection = self.tree.selected_window_under(self.tree.selection(layout));
                let mut raise_windows = self.tree.visible_windows_under(self.tree.root(layout));
                // We need to focus some window to transition into floating
                // mode. If there is no selection, pick a window.
                let focus_window = selection.or_else(|| raise_windows.pop());
                return EventResponse {
                    frame_overrides: vec![],
                    raise_windows,
                    focus_window,
                };
            } else {
                let mut raise_windows: Vec<_> = self
                    .active_floating_windows
                    .in_space(space)
                    .filter(|&wid| Some(wid) != self.last_floating_focus)
                    .filter(|&wid| !self.scratchpads.is_scratchpad(wid))
                    .collect();
                // We need to focus some window to transition into floating
                // mode. If there is no last floating window, pick one.
                let focus_window = self.last_floating_focus.or_else(|| raise_windows.pop());
                return EventResponse {
                    frame_overrides: vec![],
                    raise_windows,
                    focus_window,
                };
            }
        }

        // Remaining commands only work for tiling layout.
        if is_floating {
            return EventResponse::default();
        }

        let next_space = |direction| {
            // Pick another space based on the order in visible_spaces.
            if visible_spaces.len() <= 1 {
                return None;
            }
            let idx = visible_spaces.iter().enumerate().find(|(_, s)| **s == space)?.0;
            let idx = match direction {
                Direction::Left | Direction::Up => idx as i32 - 1,
                Direction::Right | Direction::Down => idx as i32 + 1,
            };
            let idx = idx.rem_euclid(visible_spaces.len() as i32);
            Some(visible_spaces[idx as usize])
        };

        match command {
            // Handled above.
            LayoutCommand::ToggleWindowFloating => unreachable!(),
            LayoutCommand::ToggleFocusFloating => unreachable!(),

            LayoutCommand::NextLayout => {
                // FIXME: Update windows in the new layout.
                let layout =
                    Self::change_layout_index_filtered(mapping, &self.tree, 1, self.scroll_enabled);
                if let Some(wid) = self.focused_window
                    && let Some(node) = self.tree.window_node(layout, wid)
                {
                    self.tree.select(node);
                }
                EventResponse::default()
            }
            LayoutCommand::PrevLayout => {
                // FIXME: Update windows in the new layout.
                let layout = Self::change_layout_index_filtered(
                    mapping,
                    &self.tree,
                    -1,
                    self.scroll_enabled,
                );
                if let Some(wid) = self.focused_window
                    && let Some(node) = self.tree.window_node(layout, wid)
                {
                    self.tree.select(node);
                }
                EventResponse::default()
            }
            LayoutCommand::MoveFocus(direction) => {
                let is_scroll = self.tree.is_scroll_layout(layout);
                let use_wrapping = self.scroll_enabled
                    && is_scroll
                    && self.scroll_config().infinite_loop
                    && matches!(direction, Direction::Left | Direction::Right);
                let new_focus = if use_wrapping {
                    self.tree.traverse_scroll_wrapping(
                        layout,
                        self.tree.selection(layout),
                        direction,
                    )
                } else {
                    self.tree.traverse(self.tree.selection(layout), direction)
                }
                .or_else(|| {
                    let layout = self.layout(next_space(direction)?);
                    Some(self.tree.selection(layout))
                });
                if new_focus.is_some() && is_scroll {
                    self.clear_user_scrolling(space);
                }
                let focus_window = new_focus.and_then(|new| self.tree.window_at(new));
                let raise_windows = new_focus
                    .map(|new| self.tree.select_returning_surfaced_windows(new))
                    .unwrap_or_default();
                EventResponse {
                    frame_overrides: vec![],
                    focus_window,
                    raise_windows,
                }
            }
            LayoutCommand::FocusNext => {
                let new_focus = self.tree.focus_next(layout, self.tree.selection(layout));
                let focus_window = new_focus.and_then(|new| self.tree.window_at(new));
                let raise_windows = new_focus
                    .map(|new| self.tree.select_returning_surfaced_windows(new))
                    .unwrap_or_default();
                EventResponse {
                    frame_overrides: vec![],
                    focus_window,
                    raise_windows,
                }
            }
            LayoutCommand::FocusPrev => {
                let new_focus = self.tree.focus_prev(layout, self.tree.selection(layout));
                let focus_window = new_focus.and_then(|new| self.tree.window_at(new));
                let raise_windows = new_focus
                    .map(|new| self.tree.select_returning_surfaced_windows(new))
                    .unwrap_or_default();
                EventResponse {
                    frame_overrides: vec![],
                    focus_window,
                    raise_windows,
                }
            }
            LayoutCommand::Ascend => {
                self.tree.ascend_selection(layout);
                EventResponse::default()
            }
            LayoutCommand::Descend => {
                self.tree.descend_selection(layout);
                EventResponse::default()
            }
            LayoutCommand::MoveNode(direction) => {
                let selection = self.tree.selection(layout);
                if !self.tree.move_node(layout, selection, direction) {
                    if let Some(new_space) = next_space(direction) {
                        let new_layout = self.layout(new_space);
                        self.tree.move_node_after(self.tree.selection(new_layout), selection);
                    }
                }
                EventResponse {
                    focus_window: self.tree.selected_window_under(selection),
                    ..Default::default()
                }
            }
            LayoutCommand::Split(orientation) => {
                // Don't mark as written yet, since merely splitting doesn't
                // usually have a visible effect.
                let selection = self.tree.selection(layout);
                self.tree.nest_in_container(layout, selection, ContainerKind::from(orientation));
                EventResponse::default()
            }
            LayoutCommand::ToggleOrientation => {
                if let Some(parent) = self.tree.selection(layout).parent(self.tree.map()) {
                    let kind = self.tree.container_kind(parent);
                    self.tree.set_container_kind(parent, kind.flip());
                }
                EventResponse::default()
            }
            LayoutCommand::Group(orientation) => {
                if let Some(parent) = self.tree.selection(layout).parent(self.tree.map()) {
                    self.tree.set_container_kind(parent, ContainerKind::group(orientation));
                }
                EventResponse::default()
            }
            LayoutCommand::Ungroup => {
                if let Some(parent) = self.tree.selection(layout).parent(self.tree.map()) {
                    if self.tree.container_kind(parent).is_group() {
                        self.tree.set_container_kind(
                            parent,
                            self.tree.last_ungrouped_container_kind(parent),
                        )
                    }
                }
                EventResponse::default()
            }
            LayoutCommand::Balance => {
                let root = self.tree.root(layout);
                self.tree.balance(root);
                EventResponse::default()
            }
            LayoutCommand::ToggleFullscreen => {
                // We don't consider this a structural change so don't save the
                // layout.
                let node = self.tree.selection(layout);
                if self.tree.toggle_fullscreen(node) {
                    // If we have multiple windows in the newly fullscreen node,
                    // make sure they are on top.
                    let node_windows = node
                        .traverse_preorder(self.tree.map())
                        .flat_map(|n| self.tree.window_at(n))
                        .collect();
                    EventResponse {
                        frame_overrides: vec![],
                        raise_windows: node_windows,
                        focus_window: None,
                    }
                } else {
                    EventResponse::default()
                }
            }
            LayoutCommand::Resize { direction, percent } => {
                let percent = percent.clamp(-100.0, 100.0);
                let node = self.tree.selection(layout);
                match direction {
                    Some(direction) => self.tree.resize(node, percent / 100.0, direction),
                    None => self.tree.resize_smart(node, percent / 100.0),
                };
                EventResponse::default()
            }
            LayoutCommand::CycleColumnWidth => {
                if !self.tree.is_scroll_layout(layout) {
                    return EventResponse::default();
                }
                let presets = &self.scroll_config().column_width_presets;
                if presets.is_empty() {
                    return EventResponse::default();
                }
                let selection = self.tree.selection(layout);
                if let Some(col) = self.tree.column_of(layout, selection) {
                    let current_proportion = self.tree.proportion(col).unwrap_or(1.0);
                    let next = presets
                        .iter()
                        .find(|&&p| p > current_proportion + 0.01)
                        .or(presets.first())
                        .copied()
                        .unwrap_or(current_proportion);
                    let delta = next - current_proportion;
                    if delta.abs() > 0.001 {
                        self.tree.resize(col, delta, Direction::Right);
                    }
                }
                EventResponse::default()
            }
            LayoutCommand::ToggleColumnTabbed => {
                if !self.tree.is_scroll_layout(layout) {
                    return EventResponse::default();
                }
                let selection = self.tree.selection(layout);
                if let Some(col) = self.tree.column_of(layout, selection) {
                    let new_kind = match self.tree.container_kind(col) {
                        ContainerKind::Vertical => ContainerKind::Tabbed,
                        ContainerKind::Tabbed => ContainerKind::Vertical,
                        other => other,
                    };
                    self.tree.set_container_kind(col, new_kind);
                }
                EventResponse::default()
            }
            LayoutCommand::ChangeLayoutKind => {
                let old_kind = self.tree.layout_kind(layout);
                let new_kind = match old_kind {
                    LayoutKind::Tree => LayoutKind::Scroll,
                    LayoutKind::Scroll => LayoutKind::Tree,
                };
                let new_layout = Self::convert_layout_kind(
                    &mut self.tree,
                    &self.scroll_cfg,
                    self.focused_window,
                    layout,
                    new_kind,
                );
                mapping.replace_active_layout(new_layout);
                self.viewports.remove(&layout);
                EventResponse::default()
            }
        }
    }
}

impl LayoutManager {
    /// Decides what toggling the named scratchpad should do. Without a bundle
    /// id to `launch`, a missing window is not shown when it appears later.
    pub fn toggle_scratchpad(
        &mut self,
        name: &str,
        launch: Option<&str>,
        state: impl Fn(WindowId) -> ScratchpadWindowState,
    ) -> ScratchpadAction {
        self.scratchpads.toggle(name, launch, state)
    }

    /// The show that a toggle left pending for the name.
    pub fn pending_scratchpad_show(&self, name: &str) -> Option<PendingShowId> {
        self.scratchpads.pending_show(name)
    }

    /// Drops a pending show whose launch failed or took too long. Returns the
    /// scratchpad name if the show was still pending.
    pub fn cancel_scratchpad_show(&mut self, id: PendingShowId) -> Option<String> {
        self.scratchpads.cancel_pending_show(id)
    }

    /// Drops the pending shows that launched an app that has quit.
    pub fn cancel_scratchpad_shows_for_app(&mut self, bundle_id: &str) {
        self.scratchpads.cancel_pending_shows_for_app(bundle_id);
    }

    /// The desktop number a newly opened window should be moved to, from the
    /// `space` of the first window rule it matches.
    pub fn rule_space(&self, info: &LayoutWindowInfo) -> Option<u32> {
        space_rule(&self.window_rules, info)
    }

    /// Whether the window is in the layout of any space, tiled or floating.
    pub fn has_window_anywhere(&self, wid: WindowId) -> bool {
        self.tree.has_window(wid) || self.floating_windows.contains(&wid)
    }

    pub fn scratchpad_window(&self, name: &str) -> Option<WindowId> {
        self.scratchpads.window(name).map(|(wid, _)| wid)
    }

    pub fn scratchpad_frame(&self, wid: WindowId) -> Option<FractionalRect> {
        let name = self.scratchpads.name_of(wid)?;
        self.scratchpads.window(name).map(|(_, frame)| frame)
    }

    /// The next scratchpad window that should be shown now because it
    /// appeared after a toggle launched its app. Must be drained after every
    /// [`LayoutManager::handle_event`].
    pub fn take_scratchpad_to_show(&mut self) -> Option<(WindowId, FractionalRect)> {
        while !self.scratchpads_to_show.is_empty() {
            let wid = self.scratchpads_to_show.remove(0);
            if let Some(frame) = self.scratchpad_frame(wid) {
                return Some((wid, frame));
            }
        }
        None
    }

    fn register_scratchpad(&mut self, wid: WindowId, info: &LayoutWindowInfo) {
        let Some((name, frame)) = scratchpad_rule(&self.window_rules, info) else {
            if let Some(name) = self.scratchpads.remove_window(wid) {
                debug!(?wid, name, "Window no longer matches a scratchpad rule");
            }
            return;
        };
        if !self.scratchpads.register(name, wid, frame) {
            debug!(?wid, name, "Scratchpad already has a window");
            return;
        }
        if self.scratchpads.take_pending_show(name) {
            self.scratchpads_to_show.push(wid);
        }
    }

    fn is_floating(&self) -> bool {
        if let Some(focus) = self.focused_window {
            self.floating_windows.contains(&focus)
        } else {
            false
        }
    }

    fn add_floating_window(&mut self, wid: WindowId, space: Option<SpaceId>) {
        if let Some(space) = space {
            self.active_floating_windows.insert(space, wid);
        }
        self.floating_windows.insert(wid);
    }

    fn remove_floating_window(&mut self, wid: WindowId, space: Option<SpaceId>) {
        if let Some(space) = space {
            let layout = self.layout(space);
            let selection = self.tree.selection(layout);
            let node = self.tree.add_window_after(layout, selection, wid);
            self.tree.select(node);
            self.active_floating_windows.remove(space, wid);
        }
        self.floating_windows.remove(&wid);
    }
}

/// Tracks which floating windows are present on each space.
#[derive(Default)]
struct ActiveFloatingWindows {
    by_space: HashMap<SpaceId, HashMap<pid_t, HashSet<WindowId>>>,
}

impl ActiveFloatingWindows {
    fn insert(&mut self, space: SpaceId, wid: WindowId) {
        self.by_space.entry(space).or_default().entry(wid.pid).or_default().insert(wid);
    }

    fn remove(&mut self, space: SpaceId, wid: WindowId) {
        if let Some(by_pid) = self.by_space.get_mut(&space)
            && let Some(wids) = by_pid.get_mut(&wid.pid)
        {
            wids.remove(&wid);
        }
    }

    /// Clears the set of floating windows for one app on one space and returns a
    /// handle for inserting that app's current floating windows.
    fn reset_app(&mut self, space: SpaceId, pid: pid_t) -> &mut HashSet<WindowId> {
        let set = self.by_space.entry(space).or_default().entry(pid).or_default();
        set.clear();
        set
    }

    fn in_space(&self, space: SpaceId) -> impl Iterator<Item = WindowId> + '_ {
        self.by_space
            .get(&space)
            .into_iter()
            .flat_map(|by_pid| by_pid.values().flatten().copied())
    }
}

impl LayoutManager {
    pub fn calculate_layout(
        &self,
        space: SpaceId,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> Vec<(WindowId, CGRect)> {
        let layout = self.layout(space);
        //debug!("{}", self.tree.draw_tree(space));
        let frames = self.tree.calculate_layout(layout, screen, config);
        if self.scroll_enabled && self.tree.is_scroll_layout(layout) {
            if let Some(vp) = self.viewports.get(&layout) {
                return vp.apply_viewport_to_frames(screen, frames, now);
            }
        }
        frames
    }

    pub fn calculate_layout_and_groups(
        &self,
        space: SpaceId,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> (Vec<(WindowId, CGRect)>, Vec<crate::model::GroupBarInfo>) {
        let layout = self.layout(space);
        let (sizes, mut groups) = self.tree.calculate_layout_and_groups(layout, screen, config);
        if self.is_floating() {
            // Make sure group bars don't cover the floating windows.
            for group in &mut groups {
                group.is_on_top = false;
            }
        }
        if self.scroll_enabled && self.tree.is_scroll_layout(layout) {
            if let Some(vp) = self.viewports.get(&layout) {
                let transformed = vp.apply_viewport_to_frames(screen, sizes, now);
                for group in &mut groups {
                    group.indicator_frame = vp.offset_rect(group.indicator_frame, now);
                }
                return (transformed, groups);
            }
        }
        (sizes, groups)
    }
}

impl LayoutManager {
    fn scroll_config(&self) -> &ScrollConfig {
        &self.scroll_cfg
    }

    fn add_scroll_window(&mut self, layout: LayoutId, wid: WindowId) {
        let new_column = self.scroll_config().new_window_in_column == NewWindowPlacement::NewColumn;
        self.tree.add_window_to_scroll_column_with_visible(
            layout,
            wid,
            new_column,
            self.scroll_config().visible_columns,
        );
    }

    pub fn viewport(&self, layout: LayoutId) -> Option<&ViewportState> {
        self.viewports.get(&layout)
    }

    pub fn viewport_mut(&mut self, layout: LayoutId, screen_width: f64) -> &mut ViewportState {
        self.viewports.entry(layout).or_insert_with(|| ViewportState::new(screen_width))
    }

    pub fn clear_user_scrolling(&mut self, space: SpaceId) {
        let layout = self.layout(space);
        if let Some(vp) = self.viewports.get_mut(&layout) {
            vp.user_scrolling = false;
        }
    }

    pub fn update_viewport_for_focus(
        &mut self,
        space: SpaceId,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) {
        if !self.scroll_enabled {
            return;
        }
        let layout = self.layout(space);
        if !self.tree.is_scroll_layout(layout) {
            return;
        }

        if self.viewport(layout).map_or(false, |vp| vp.user_scrolling) {
            return;
        }

        let frames = self.tree.calculate_layout(layout, screen, config);
        let selection = self.tree.selection(layout);
        let sel_wid = self.tree.selected_window_under(selection);
        let columns = self.tree.columns(layout);
        let col = self.tree.column_of(layout, selection);
        let center_mode = config.settings.experimental.scroll.center_focused_column;
        let gap = config.settings.inner_gap;

        let vp = self.viewport_mut(layout, screen.size.width);
        vp.set_screen(screen);

        if let Some(wid) = sel_wid {
            if let Some((_, frame)) = frames.iter().find(|(w, _)| *w == wid) {
                if let Some(c) = col {
                    let col_idx = columns.iter().position(|&n| n == c).unwrap_or(0);
                    vp.ensure_column_visible(
                        col_idx,
                        frame.origin.x,
                        frame.size.width,
                        center_mode,
                        gap,
                        now,
                    );
                }
            }
        }
        if !config.settings.animate {
            let target = vp.target_offset();
            vp.snap_to_offset(target);
        }
    }

    pub fn has_active_scroll_animation(&self, now: Instant) -> bool {
        if !self.scroll_enabled {
            return false;
        }
        self.viewports.values().any(|vp| vp.is_animating(now))
    }

    pub fn tick_viewports(&mut self, now: Instant) {
        for vp in self.viewports.values_mut() {
            vp.tick(now);
        }
    }

    /// Moves every animating viewport straight to its target.
    pub fn snap_viewports(&mut self) {
        for vp in self.viewports.values_mut() {
            if let ScrollState::Animating(_) = vp.scroll {
                let target = vp.target_offset();
                vp.snap_to_offset(target);
                vp.user_scrolling = false;
            }
        }
    }

    /// The deltas are in points for continuous (trackpad) events and in lines
    /// for mouse wheel events. A positive delta on either axis moves to the
    /// previous column.
    pub fn handle_scroll_wheel(
        &mut self,
        space: SpaceId,
        delta_x: f64,
        delta_y: f64,
        continuous: bool,
        phase: ScrollPhase,
        screen: &CGRect,
    ) -> EventResponse {
        self.generation += 1;
        if !self.scroll_enabled || phase == ScrollPhase::Momentum {
            return EventResponse::default();
        }
        let layout = self.layout(space);
        if !self.tree.is_scroll_layout(layout) {
            return EventResponse::default();
        }

        let columns = self.tree.columns(layout);
        let col_count = columns.len();
        if col_count == 0 {
            return EventResponse::default();
        }

        let step_threshold = screen.size.width / col_count.min(3) as f64;

        let sensitivity = self.scroll_cfg.scroll_sensitivity;
        let (dx, dy) = if self.scroll_cfg.invert_scroll_direction {
            (-delta_x, -delta_y)
        } else {
            (delta_x, delta_y)
        };

        let vp = self.viewport_mut(layout, screen.size.width);
        vp.set_screen(*screen);

        let steps = if continuous {
            let scale = sensitivity / CONTINUOUS_SCROLL_REFERENCE_SENSITIVITY;
            if phase == ScrollPhase::None {
                // No gesture boundaries: one column per swipe distance.
                vp.accumulate_scroll(dominant_axis(dx, dy) * scale, TRACKPAD_SWIPE_PT)
            } else {
                if phase == ScrollPhase::Began {
                    vp.swipe.begin();
                }
                let steps = vp.swipe.add(dx * scale, dy * scale, TRACKPAD_SWIPE_PT);
                if phase == ScrollPhase::Ended {
                    vp.swipe.end();
                }
                steps
            }
        } else {
            let delta = dominant_axis(dx, dy);
            let is_discrete = delta.abs() < 10.0 && delta.fract() == 0.0;
            if delta == 0.0 {
                None
            } else if is_discrete {
                vp.reset_scroll_progress();
                vp.accumulate_scroll(delta.signum() * step_threshold, step_threshold)
            } else {
                vp.accumulate_scroll(delta * sensitivity, step_threshold)
            }
        };
        let Some(steps) = steps else {
            return EventResponse::default();
        };

        let selection = self.tree.selection(layout);
        let direction = if steps < 0 {
            Direction::Right
        } else {
            Direction::Left
        };
        let abs_steps = steps.unsigned_abs().min(16) as usize;

        let mut current = selection;
        for _ in 0..abs_steps {
            let next = if self.scroll_config().infinite_loop {
                self.tree.traverse_scroll_wrapping(layout, current, direction)
            } else {
                self.tree.traverse(current, direction)
            };
            match next {
                Some(n) => current = n,
                None => break,
            }
        }

        if current == selection {
            return EventResponse::default();
        }

        self.clear_user_scrolling(space);
        let focus_window = self.tree.window_at(current);
        let raise_windows = self.tree.select_returning_surfaced_windows(current);
        EventResponse {
            frame_overrides: vec![],
            focus_window,
            raise_windows,
        }
    }

    /// Whether the app under `point` would start a resize once clicked.
    ///
    /// The resize itself is performed by the app; we get updates through
    /// [`LayoutEvent::WindowResized`].
    pub(crate) fn is_on_scroll_resize_edge(
        &self,
        space: SpaceId,
        point: CGPoint,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> bool {
        if !self.scroll_enabled {
            return false;
        }
        let Some(layout) = self.try_layout(space) else {
            return false;
        };
        if !self.tree.is_scroll_layout(layout) {
            return false;
        }
        let frames = self.calculate_layout(space, screen, config, now);
        frames.iter().any(|(_, frame)| is_in_resize_band(point, *frame))
    }

    pub fn hit_test_scroll_window(
        &self,
        space: SpaceId,
        point: CGPoint,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> Option<(WindowId, NodeId)> {
        if !self.scroll_enabled {
            return None;
        }
        let layout = self.try_layout(space)?;
        if !self.tree.is_scroll_layout(layout) {
            return None;
        }
        let frames = self.calculate_layout(space, screen, config, now);
        for (wid, frame) in &frames {
            if frame.contains(point) {
                let node = self.tree.window_node(layout, *wid)?;
                return Some((*wid, node));
            }
        }
        None
    }

    /// Call this when a user resize of a tiled window ends, so the viewport
    /// is free to follow the selected column again.
    pub fn end_user_resize(&mut self, space: SpaceId) {
        if !self.scroll_enabled {
            return;
        }
        self.clear_user_scrolling(space);
    }

    pub fn begin_interactive_move(
        &mut self,
        space: SpaceId,
        wid: WindowId,
        node: NodeId,
        mouse: CGPoint,
    ) -> bool {
        if self.interactive_move.is_some() {
            return false;
        }
        let layout_id = self.layout(space);
        self.interactive_move = Some(InteractiveScrollMove {
            layout_id,
            window_id: wid,
            window_node: node,
            start_mouse: mouse,
            drag_active: false,
        });
        true
    }

    pub fn update_interactive_move(
        &mut self,
        mouse: CGPoint,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> bool {
        self.drop_stale_interactive_state();
        let Some(state) = self.interactive_move.as_mut() else {
            return false;
        };
        if !state.drag_active {
            let dx = mouse.x - state.start_mouse.x;
            let dy = mouse.y - state.start_mouse.y;
            if (dx * dx + dy * dy).sqrt() < MOVE_DRAG_THRESHOLD {
                return false;
            }
            state.drag_active = true;
        }
        let source_node = state.window_node;
        let source_wid = state.window_id;
        let layout = state.layout_id;
        let frames = self.tree.calculate_layout(layout, screen, config);
        let vp_opt = self.viewports.get(&layout);

        for (wid, frame) in &frames {
            if *wid == source_wid {
                continue;
            }

            let target_frame;
            if let Some(vp) = vp_opt {
                if !vp.is_visible(*frame, now) {
                    continue;
                }
                target_frame = vp.offset_rect(*frame, now);
            } else {
                target_frame = *frame;
            }

            if target_frame.contains(mouse)
                && let Some(target_node) = self.tree.window_node(layout, *wid)
            {
                self.tree.swap_windows(source_node, target_node);
                self.generation += 1;
                if let Some(state) = self.interactive_move.as_mut() {
                    state.window_node = target_node;
                }
                return true;
            }
        }
        false
    }

    pub fn end_interactive_move(
        &mut self,
        space: SpaceId,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) {
        if self.interactive_move.take().is_some() {
            self.clear_user_scrolling(space);
            self.update_viewport_for_focus(space, screen, config, now);
        }
    }

    pub fn cancel_interactive_state(&mut self) {
        self.interactive_move = None;
    }

    /// Drops interactive state that refers to a node the tree no longer has.
    fn drop_stale_interactive_state(&mut self) {
        if let Some(state) = &self.interactive_move
            && !self.tree.map().contains(state.window_node)
        {
            self.interactive_move = None;
        }
    }

    fn cancel_interactive_state_for(&mut self, wid: WindowId) {
        if self.interactive_move.as_ref().is_some_and(|state| state.window_id == wid) {
            self.interactive_move = None;
        }
    }

    pub fn has_interactive_state(&self) -> bool {
        self.interactive_move.is_some()
    }
}

impl LayoutManager {
    fn try_layout(&self, space: SpaceId) -> Option<LayoutId> {
        self.layout_mapping.get(&space)?.active_layout().into()
    }

    /// Whether `space` has been exposed and has a layout.
    pub fn has_layout(&self, space: SpaceId) -> bool {
        self.try_layout(space).is_some()
    }

    /// Whether `wid` is currently tracked on `space` (either tiled or floating).
    pub fn has_window(&self, space: SpaceId, wid: WindowId) -> bool {
        self.floating_windows.contains(&wid)
            || self
                .try_layout(space)
                .is_some_and(|layout| self.tree.window_node(layout, wid).is_some())
    }

    fn layout(&self, space: SpaceId) -> LayoutId {
        self.try_layout(space).unwrap()
    }

    /// Return the windows tiled on `space`, or nothing if it has no layout.
    #[cfg(test)]
    pub(crate) fn tiled_windows(&self, space: SpaceId) -> Vec<WindowId> {
        let Some(layout) = self.try_layout(space) else {
            return Vec::new();
        };
        self.tree.visible_windows_under(self.tree.root(layout))
    }

    fn top_layer_windows(&self, space: SpaceId) -> Vec<WindowId> {
        if self.is_floating() {
            // For now don't mess with window order if a floating window is focused.
            return Vec::new();
        }
        let Some(layout) = self.try_layout(space) else {
            return Vec::new();
        };
        self.tree.visible_windows_under(self.tree.root(layout))
    }

    /// Attach the config to a deserialized layout.
    pub fn with_restored_config(mut self, config: Arc<Config>) -> Self {
        // Only the field, not `set_config`: the caller applies the config, and
        // `set_config` also converts layouts the config no longer allows.
        self.config = config;
        self
    }

    /// A counter that changes whenever the serialized state may have changed.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn serialize_to_string(&self) -> String {
        ron::ser::to_string(&self).unwrap()
    }

    // This seems a bit messy, but it's simpler and more robust to write some
    // reactor tests as integration tests with this actor.
    #[cfg(test)]
    pub(super) fn selected_window(&mut self, space: SpaceId) -> Option<WindowId> {
        let layout = self.layout(space);
        self.tree.window_at(self.tree.selection(layout))
    }

    #[cfg(test)]
    pub(super) fn active_layout_kind(&self, space: SpaceId) -> LayoutKind {
        self.tree.layout_kind(self.layout(space))
    }

    #[cfg(test)]
    pub(super) fn floating_windows_in_space(&self, space: SpaceId) -> BTreeSet<WindowId> {
        self.active_floating_windows.in_space(space).collect()
    }

    #[cfg(test)]
    pub(super) fn floating_restore_frame(&self, wid: WindowId) -> Option<CGRect> {
        self.floating_restore_frames.get(&wid).map(|restore| restore.frame)
    }

    /// Every window present in any layout. Used by the restore snapshot tests to
    /// confirm a deserialized layout retained its window mapping.
    #[cfg(test)]
    pub(crate) fn all_windows(&self) -> std::collections::BTreeSet<WindowId> {
        self.tree
            .layouts()
            .flat_map(|layout| self.tree.visible_windows_under(self.tree.root(layout)))
            .collect()
    }
}

/// Whether `point` is in the band along `frame`'s border where a press starts
/// the app's own resize rather than landing inside the window.
///
/// A window narrower than the band is all border, so it can't be dragged by
/// its middle.
fn is_in_resize_band(point: CGPoint, frame: CGRect) -> bool {
    let threshold = RESIZE_EDGE_THRESHOLD;
    let expanded = CGRect::new(
        CGPoint::new(frame.origin.x - threshold, frame.origin.y - threshold),
        CGSize::new(
            frame.size.width + threshold * 2.0,
            frame.size.height + threshold * 2.0,
        ),
    );
    if !expanded.contains(point) {
        return false;
    }
    let near_vertical_edge = point.x < frame.origin.x + threshold
        || point.x > frame.origin.x + frame.size.width - threshold;
    let near_horizontal_edge = point.y < frame.origin.y + threshold
        || point.y > frame.origin.y + frame.size.height - threshold;
    near_vertical_edge || near_horizontal_edge
}

#[cfg(test)]
impl LayoutManager {
    pub(crate) fn new_for_test() -> Self {
        Self::new(default_config())
    }

    /// Where the space's viewport is scrolled to, for tests outside this
    /// module that can't name a `LayoutId`.
    pub(crate) fn viewport_offset_for_test(&self, space: SpaceId) -> Option<f64> {
        Some(self.viewport(self.try_layout(space)?)?.target_offset())
    }
}

#[cfg(test)]
mod tests {
    use expect_test::expect;
    use objc2_core_foundation::CGPoint;
    use pretty_assertions::assert_eq;
    use test_log::test;

    use super::*;
    use crate::config::WindowRuleConditions;
    use crate::testing::scene::Scene;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> CGRect {
        CGRect::new(CGPoint::new(x as f64, y as f64), CGSize::new(w as f64, h as f64))
    }

    fn make_windows(pid: pid_t, num: u32) -> Vec<(WindowId, LayoutWindowInfo)> {
        (1..=num).map(|idx| (WindowId::new(pid, idx), win_info())).collect()
    }

    fn win_info() -> LayoutWindowInfo {
        LayoutWindowInfo {
            frame: CGRect::ZERO,
            bundle_id: None,
            app_name: None,
            title: None,
            layer: Some(0),
            is_standard: true,
            is_resizable: true,
            ax_role: String::new(),
            ax_subrole: None,
        }
    }

    fn config_with_scroll(enable: bool, default_layout_kind: LayoutKind) -> Arc<Config> {
        let mut config = Config::default();
        config.settings.experimental.scroll.enable = enable;
        config.settings.default_layout_kind = default_layout_kind;
        Arc::new(config)
    }

    #[test]
    fn no_rules_falls_back_to_builtin_heuristics() {
        let mut info = win_info();
        assert_eq!(classify_window(&[], &info), WindowClass::Regular);
        info.is_standard = false;
        assert_eq!(classify_window(&[], &info), WindowClass::FloatByDefault);
    }

    #[test]
    fn space_only_rule_keeps_heuristics_and_moves_standard_windows() {
        let rules = [WindowRule {
            conditions: WindowRuleConditions {
                app_id: Some("com.example.X".into()),
                ..Default::default()
            },
            float: None,
            scratchpad: None,
            frame: None,
            space: Some(2),
        }];
        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
        assert_eq!(space_rule(&rules, &info), Some(2));

        info.bundle_id = Some("com.example.Y".into());
        assert_eq!(space_rule(&rules, &info), None);

        // Dialogs stay with the window that opened them, and still float.
        info.bundle_id = Some("com.example.X".into());
        info.is_standard = false;
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);
        assert_eq!(space_rule(&rules, &info), None);
    }

    #[test]
    fn app_id_rule_floats_matching_window_only() {
        let rules = [WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_id: Some("com.example.X".into()),
                ..Default::default()
            },
            float: Some(true),
            scratchpad: None,
            frame: None,
        }];

        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);

        info.bundle_id = Some("com.example.Y".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn earlier_rule_wins() {
        let rules = [
            WindowRule {
                space: None,
                conditions: WindowRuleConditions {
                    app_id: Some("com.example.X".into()),
                    title_regex: Some("Dialog".parse().unwrap()),
                    ..Default::default()
                },
                float: Some(true),
                scratchpad: None,
                frame: None,
            },
            WindowRule {
                space: None,
                conditions: WindowRuleConditions {
                    app_id: Some("com.example.X".into()),
                    ..Default::default()
                },
                float: Some(false),
                scratchpad: None,
                frame: None,
            },
        ];

        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        info.title = Some("My Dialog".to_owned().into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);

        info.title = Some("Main Window".to_owned().into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn rule_conditions_combine_with_and() {
        let rules = [WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_name: Some("Code".into()),
                title_substring: Some("Settings".into()),
                ax_role: Some("AXWindow".into()),
                ax_subrole: Some("AXDialog".into()),
                ..Default::default()
            },
            float: Some(true),
            scratchpad: None,
            frame: None,
        }];

        let mut info = win_info();
        info.app_name = Some("Visual Studio Code".into());
        info.title = Some("Settings — main".to_owned().into());
        info.ax_role = "AXWindow".into();
        info.ax_subrole = Some("AXDialog".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);

        // One mismatched condition (subrole) means the rule does not apply.
        info.ax_subrole = Some("AXStandardWindow".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn rule_conditions_match_case_insensitively() {
        let rules = [WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_id: Some("COM.EXAMPLE.x".into()),
                app_name: Some("code".into()),
                title_regex: Some("dialog".parse().unwrap()),
                title_substring: Some("SETTINGS".into()),
                ax_role: Some("axwindow".into()),
                ax_subrole: Some("AXDIALOG".into()),
            },
            float: Some(true),
            scratchpad: None,
            frame: None,
        }];

        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        info.app_name = Some("Visual Studio Code".into());
        info.title = Some("Settings Dialog".to_owned().into());
        info.ax_role = "AXWindow".into();
        info.ax_subrole = Some("AXDialog".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);
    }

    #[test]
    fn condition_does_not_match_when_attribute_is_absent() {
        // A rule that requires an attribute must not match a window that lacks
        // it; the condition should fail rather than be skipped.
        let rules = [WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_id: Some("com.example.X".into()),
                ..Default::default()
            },
            float: Some(true),
            scratchpad: None,
            frame: None,
        }];
        let mut info = win_info();
        info.bundle_id = None;
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn rule_overrides_builtin_float_heuristics() {
        // System Preferences floats by default; a rule can force it to tile.
        let rules = [WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_id: Some("com.apple.systempreferences".into()),
                ..Default::default()
            },
            float: Some(false),
            scratchpad: None,
            frame: None,
        }];
        let mut info = win_info();
        info.bundle_id = Some("com.apple.systempreferences".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);

        // A non-resizable window floats by default; a rule can force it to tile.
        let rules = [WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_id: Some("com.example.X".into()),
                ..Default::default()
            },
            float: Some(false),
            scratchpad: None,
            frame: None,
        }];
        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        info.is_resizable = false;
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn scratchpad_rule_floats_window() {
        let rules = [WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_id: Some("com.example.X".into()),
                ..Default::default()
            },
            float: None,
            scratchpad: Some("x".into()),
            frame: None,
        }];
        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);

        info.bundle_id = Some("com.example.Y".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    fn app_rule(app_id: &str, float: Option<bool>, scratchpad: Option<&str>) -> WindowRule {
        WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_id: Some(app_id.into()),
                ..Default::default()
            },
            float,
            scratchpad: scratchpad.map(Into::into),
            frame: None,
        }
    }

    #[test]
    fn scratchpad_rule_with_float_true_floats_window() {
        let rules = [app_rule("com.example.X", Some(true), Some("x"))];
        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);
    }

    #[test]
    fn first_matching_rule_decides_between_scratchpad_and_tiling() {
        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        info.is_resizable = false;

        let scratchpad_first = [
            app_rule("com.example.X", None, Some("x")),
            app_rule("com.example.X", Some(false), None),
        ];
        assert_eq!(
            classify_window(&scratchpad_first, &info),
            WindowClass::FloatByDefault
        );

        let tiling_first = [
            app_rule("com.example.X", Some(false), None),
            app_rule("com.example.X", None, Some("x")),
        ];
        assert_eq!(classify_window(&tiling_first, &info), WindowClass::Regular);
    }

    #[test]
    fn scratchpad_rule_cannot_track_phantom_windows() {
        let rules = [WindowRule {
            space: None,
            conditions: WindowRuleConditions::default(),
            float: None,
            scratchpad: Some("x".into()),
            frame: None,
        }];
        let mut info = win_info();
        info.layer = Some(3);
        assert_eq!(classify_window(&rules, &info), WindowClass::Untracked);
    }

    #[test]
    fn rules_cannot_override_untracked_phantom_windows() {
        let rules = [WindowRule {
            space: None,
            conditions: WindowRuleConditions::default(),
            float: Some(true),
            scratchpad: None,
            frame: None,
        }];
        let mut info = win_info();
        info.layer = Some(3);
        assert_eq!(classify_window(&rules, &info), WindowClass::Untracked);
    }

    fn scratchpad_manager(frame: Option<FractionalRect>) -> (LayoutManager, SpaceId) {
        let mut config = Config::default();
        config.window_rules = vec![WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_id: Some("com.example.pad".into()),
                ..Default::default()
            },
            float: None,
            scratchpad: Some("k".into()),
            frame,
        }];
        let mut mgr = LayoutManager::new_for_test();
        mgr.set_config(&Arc::new(config));
        let space = SpaceId::new(1);
        _ = mgr.handle_event(LayoutEvent::SpaceExposed(space, rect(0, 0, 120, 120).size));
        (mgr, space)
    }

    fn pad_info() -> LayoutWindowInfo {
        LayoutWindowInfo {
            bundle_id: Some("com.example.pad".into()),
            ..win_info()
        }
    }

    const PAD: Option<&str> = Some("com.example.pad");

    const SHOWN: ScratchpadWindowState = ScratchpadWindowState {
        app_hidden: false,
        focused: true,
        on_active_space: true,
    };

    #[test]
    fn scratchpad_candidates_are_registered_without_layout_changes() {
        let (mut mgr, space) = scratchpad_manager(None);
        let tiled = make_windows(1, 1);
        _ = mgr.handle_event(LayoutEvent::WindowsOnScreenUpdated(space, 1, tiled.clone()));
        let before =
            mgr.calculate_layout(space, rect(0, 0, 120, 120), &Config::default(), Instant::now());

        let pad = WindowId::new(2, 2);
        let other = WindowId::new(2, 1);
        let mut candidates = vec![(pad, pad_info()), (other, pad_info())];
        // A tiled window is not taken even if a rule would float it now.
        candidates.insert(0, (tiled[0].0, pad_info()));
        _ = mgr.handle_event(LayoutEvent::ScratchpadCandidates(candidates));

        assert_eq!(mgr.scratchpad_window("k"), Some(pad));
        assert!(mgr.floating_windows_in_space(space).is_empty());
        assert_eq!(
            mgr.calculate_layout(space, rect(0, 0, 120, 120), &Config::default(), Instant::now()),
            before
        );
        assert_eq!(mgr.take_scratchpad_to_show(), None);
    }

    #[test]
    fn scratchpad_windows_are_registered_and_float() {
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        let pad = WindowId::new(2, 1);
        let mut windows = make_windows(1, 1);
        windows.push((pad, pad_info()));
        windows.push((WindowId::new(2, 2), pad_info()));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, windows[..1].to_vec()));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 2, windows[1..].to_vec()));

        assert_eq!(mgr.scratchpad_window("k"), Some(pad));
        assert_eq!(mgr.scratchpad_frame(pad), Some(FractionalRect::DEFAULT));
        // The second window of the app floats but is not the scratchpad.
        assert_eq!(mgr.scratchpad_frame(WindowId::new(2, 2)), None);
        assert_eq!(
            mgr.floating_windows_in_space(space),
            [pad, WindowId::new(2, 2)].into_iter().collect()
        );
        assert_eq!(
            mgr.layout_sorted(space, rect(0, 0, 120, 120)),
            vec![(WindowId::new(1, 1), rect(0, 0, 120, 120))]
        );
        assert_eq!(mgr.take_scratchpad_to_show(), None);
    }

    #[test]
    fn restored_floating_window_is_registered() {
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        let pad = WindowId::new(2, 1);
        mgr.floating_windows.insert(pad);
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 2, vec![(pad, pad_info())]));
        assert_eq!(mgr.scratchpad_window("k"), Some(pad));
    }

    #[test]
    fn scratchpad_toggle_decides_from_window_state() {
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        let pad = WindowId::new(2, 1);
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        assert_eq!(
            mgr.toggle_scratchpad("k", PAD, |_| SHOWN),
            ScratchpadAction::Hide(pad)
        );
        let hidden = ScratchpadWindowState { app_hidden: true, ..SHOWN };
        assert_eq!(
            mgr.toggle_scratchpad("k", None, |_| hidden),
            ScratchpadAction::Show(pad)
        );
        assert_eq!(mgr.take_scratchpad_to_show(), None);
    }

    #[test]
    fn launched_scratchpad_is_shown_once_when_it_appears() {
        use LayoutEvent::*;
        let frame = FractionalRect {
            x: 0.0,
            y: 0.5,
            width: 1.0,
            height: 0.5,
        };
        let (mut mgr, space) = scratchpad_manager(Some(frame));
        assert_eq!(
            mgr.toggle_scratchpad("k", PAD, |_| unreachable!()),
            ScratchpadAction::Launch
        );
        let pad = WindowId::new(2, 1);
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        assert_eq!(mgr.take_scratchpad_to_show(), Some((pad, frame)));
        assert_eq!(mgr.take_scratchpad_to_show(), None);

        _ = mgr.handle_event(WindowRemoved(pad));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(2, 3), pad_info()));
        assert_eq!(mgr.take_scratchpad_to_show(), None);
    }

    #[test]
    fn scratchpad_is_not_shown_without_launch() {
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        assert_eq!(
            mgr.toggle_scratchpad("k", None, |_| unreachable!()),
            ScratchpadAction::Launch
        );
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(2, 1), pad_info()));
        assert_eq!(mgr.take_scratchpad_to_show(), None);

        _ = mgr.toggle_scratchpad("other", PAD, |_| unreachable!());
        let id = mgr.pending_scratchpad_show("other").unwrap();
        assert_eq!(mgr.cancel_scratchpad_show(id), Some("other".to_owned()));
        let rules = mgr.window_rules.clone();
        mgr.window_rules = vec![WindowRule {
            scratchpad: Some("other".into()),
            ..rules[0].clone()
        }];
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(3, 1), pad_info()));
        assert_eq!(mgr.scratchpad_window("other"), Some(WindowId::new(3, 1)));
        assert_eq!(mgr.take_scratchpad_to_show(), None);
    }

    fn set_scratchpad_rule(mgr: &mut LayoutManager, name: Option<&str>) {
        let mut config = Config::default();
        config.window_rules = name
            .map(|name| WindowRule {
                space: None,
                conditions: WindowRuleConditions {
                    app_id: Some("com.example.pad".into()),
                    ..Default::default()
                },
                float: None,
                scratchpad: Some(name.into()),
                frame: None,
            })
            .into_iter()
            .collect();
        mgr.set_config(&Arc::new(config));
    }

    #[test]
    fn reload_without_the_rule_forgets_the_scratchpad() {
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        let pad = WindowId::new(2, 1);
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        set_scratchpad_rule(&mut mgr, None);
        assert_eq!(mgr.scratchpad_window("k"), None);
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 2, vec![(pad, pad_info())]));
        assert_eq!(mgr.scratchpad_frame(pad), None);
        assert_eq!(
            mgr.floating_windows_in_space(space),
            [pad].into_iter().collect(),
            "the window keeps floating"
        );
    }

    #[test]
    fn reload_drops_the_pending_show_of_a_removed_name() {
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        _ = mgr.toggle_scratchpad("k", PAD, |_| unreachable!());
        set_scratchpad_rule(&mut mgr, Some("j"));
        let pad = WindowId::new(2, 1);
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        assert_eq!(mgr.scratchpad_window("j"), Some(pad));
        assert_eq!(mgr.take_scratchpad_to_show(), None);

        // A pending show of a name that is still configured survives.
        _ = mgr.handle_event(WindowRemoved(pad));
        _ = mgr.toggle_scratchpad("j", PAD, |_| unreachable!());
        set_scratchpad_rule(&mut mgr, Some("j"));
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        assert_eq!(
            mgr.take_scratchpad_to_show(),
            Some((pad, FractionalRect::DEFAULT))
        );
    }

    #[test]
    fn renamed_rule_moves_the_window_on_refresh() {
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        let pad = WindowId::new(2, 1);
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        set_scratchpad_rule(&mut mgr, Some("j"));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 2, vec![(pad, pad_info())]));
        assert_eq!(mgr.scratchpad_window("k"), None);
        assert_eq!(mgr.scratchpad_window("j"), Some(pad));
    }

    #[test]
    fn scratchpads_registered_by_one_event_are_all_shown() {
        use LayoutEvent::*;
        let rule = |subrole: &str, name: &str| WindowRule {
            space: None,
            conditions: WindowRuleConditions {
                app_id: Some("com.example.pad".into()),
                ax_subrole: Some(subrole.into()),
                ..Default::default()
            },
            float: None,
            scratchpad: Some(name.into()),
            frame: None,
        };
        let mut config = Config::default();
        config.window_rules = vec![rule("AXMain", "k"), rule("AXMini", "j")];
        let mut mgr = LayoutManager::new_for_test();
        mgr.set_config(&Arc::new(config));
        let space = SpaceId::new(1);
        _ = mgr.handle_event(SpaceExposed(space, rect(0, 0, 120, 120).size));
        _ = mgr.toggle_scratchpad("k", PAD, |_| unreachable!());
        _ = mgr.toggle_scratchpad("j", PAD, |_| unreachable!());

        let info = |subrole: &str| LayoutWindowInfo {
            ax_subrole: Some(subrole.into()),
            ..pad_info()
        };
        let (main, mini) = (WindowId::new(2, 1), WindowId::new(2, 2));
        _ = mgr.handle_event(WindowsOnScreenUpdated(
            space,
            2,
            vec![(main, info("AXMain")), (mini, info("AXMini"))],
        ));
        assert_eq!(
            mgr.take_scratchpad_to_show(),
            Some((main, FractionalRect::DEFAULT))
        );
        assert_eq!(
            mgr.take_scratchpad_to_show(),
            Some((mini, FractionalRect::DEFAULT))
        );
        assert_eq!(mgr.take_scratchpad_to_show(), None);
    }

    #[test]
    fn scratchpad_show_is_dropped_when_it_expires_or_the_app_quits() {
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        let pad = WindowId::new(2, 1);
        _ = mgr.toggle_scratchpad("k", PAD, |_| unreachable!());
        let id = mgr.pending_scratchpad_show("k").unwrap();
        assert_eq!(mgr.cancel_scratchpad_show(id), Some("k".to_owned()));
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        assert_eq!(mgr.take_scratchpad_to_show(), None);

        _ = mgr.handle_event(WindowRemoved(pad));
        _ = mgr.toggle_scratchpad("k", PAD, |_| unreachable!());
        mgr.cancel_scratchpad_shows_for_app("com.example.other");
        assert!(mgr.pending_scratchpad_show("k").is_some());
        mgr.cancel_scratchpad_shows_for_app("com.example.pad");
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        assert_eq!(mgr.take_scratchpad_to_show(), None);
    }

    #[test]
    fn closed_scratchpad_app_is_forgotten() {
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        _ = mgr.toggle_scratchpad("k", PAD, |_| unreachable!());
        let pad = WindowId::new(2, 1);
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        _ = mgr.handle_event(AppClosed(2));
        assert_eq!(mgr.scratchpad_window("k"), None);
        assert_eq!(mgr.take_scratchpad_to_show(), None);
    }

    #[test]
    fn scratchpad_windows_are_skipped_by_focus_floating() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        let pad = WindowId::new(2, 1);
        let other = WindowId::new(3, 1);
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, make_windows(1, 1)));
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        _ = mgr.handle_event(WindowFocused(vec![space], pad, false));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(1, 1), false));

        // Only the scratchpad floats: nothing to switch to.
        let response = mgr.handle_command(Some(space), &[space], ToggleFocusFloating);
        assert_eq!(response.focus_window, None);
        assert_eq!(response.raise_windows, vec![]);

        let mut floating = win_info();
        floating.is_standard = false;
        _ = mgr.handle_event(WindowAdded(space, other, floating));
        let response = mgr.handle_command(Some(space), &[space], ToggleFocusFloating);
        assert_eq!(response.focus_window, Some(other));
        assert_eq!(response.raise_windows, vec![]);
    }

    #[test]
    fn scratchpad_window_cannot_be_tiled() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let (mut mgr, space) = scratchpad_manager(None);
        let pad = WindowId::new(2, 1);
        _ = mgr.handle_event(WindowAdded(space, pad, pad_info()));
        _ = mgr.handle_event(WindowFocused(vec![space], pad, false));
        _ = mgr.handle_command(Some(space), &[space], ToggleWindowFloating);
        assert_eq!(mgr.floating_windows_in_space(space), [pad].into_iter().collect());
        assert_eq!(mgr.layout_sorted(space, rect(0, 0, 120, 120)), vec![]);
    }

    #[test]
    fn set_config_drops_invalid_rules_and_clamps_frames() {
        let bad_frame = FractionalRect {
            x: f64::NAN,
            y: -1.0,
            width: 2.0,
            height: f64::NAN,
        };
        let (mut mgr, _) = scratchpad_manager(Some(bad_frame));
        assert_eq!(mgr.window_rules.len(), 1);
        assert_eq!(
            mgr.window_rules[0].frame,
            Some(FractionalRect {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 0.05,
            })
        );

        let mut config = Config::default();
        config.window_rules = vec![
            app_rule("com.example.X", None, None),
            app_rule("com.example.Y", Some(false), Some("y")),
            app_rule("com.example.Z", Some(true), None),
        ];
        mgr.set_config(&Arc::new(config));
        assert_eq!(
            mgr.window_rules,
            vec![app_rule("com.example.Z", Some(true), None)]
        );
    }

    impl LayoutManager {
        fn layout_sorted(&self, space: SpaceId, screen: CGRect) -> Vec<(WindowId, CGRect)> {
            let mut layout = self.calculate_layout(
                space,
                screen,
                &Config::default(), // TODO stop being lazy
                Instant::now(),
            );
            layout.sort_by_key(|(wid, _)| *wid);
            layout
        }

        fn scene(&self, space: SpaceId, screen: CGRect) -> Scene {
            Scene::of(screen, self.layout_sorted(space, screen))
        }
    }

    #[test]
    fn it_maintains_separate_layouts_for_each_screen_size() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);
        // Set up the starting layout.
        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        _ = mgr.handle_command(Some(space), &[space], MoveNode(Direction::Up));
        let one_on_top = mgr.scene(space, screen1).draw();
        expect![[r#"
            ┌───────────────────────┐
            │ a1                    │
            │                       │
            │                       │
            │                       │
            │                       │
            ├───────────┬───────────┤
            │ a2        │ a3        │
            │           │           │
            │           │           │
            │           │           │
            │           │           │
            └───────────┴───────────┘
        "#]]
        .assert_eq(&one_on_top);

        // Introduce new screen size.
        let screen2 = rect(0, 0, 1200, 1200);
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            one_on_top,
            mgr.scene(space, screen2).draw(),
            "layout was not correctly scaled to new screen size"
        );

        // Change the layout for the second screen size.
        _ = mgr.handle_command(Some(space), &[space], MoveNode(Direction::Down));
        let three_columns = mgr.scene(space, screen2).draw();
        expect![[r#"
            ┌───────┬───────┬───────┐
            │ a1    │ a2    │ a3    │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            └───────┴───────┴───────┘
        "#]]
        .assert_eq(&three_columns);

        // Switch back to the first size; the layout should be the same as before.
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(one_on_top, mgr.scene(space, screen1).draw());

        // Switch back to the second size.
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(three_columns, mgr.scene(space, screen2).draw());
    }

    #[test]
    fn it_keeps_a_tab_reorder_to_its_screen_size() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);
        let wid = |idx| WindowId::new(pid, idx);
        let tabs = |mgr: &LayoutManager, screen| {
            let (_, groups) =
                mgr.calculate_layout_and_groups(space, screen, &Config::default(), Instant::now());
            groups[0].windows.clone()
        };

        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], wid(1), false));
        _ = mgr.handle_command(Some(space), &[space], Group(Orientation::Horizontal));
        assert_eq!(tabs(&mgr, screen1), [wid(1), wid(2), wid(3)]);

        // The second screen size starts out sharing the layout.
        let screen2 = rect(0, 0, 1200, 1200);
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(GroupTabMoved {
            space_id: space,
            tab: wid(1),
            onto: wid(3),
        });
        assert_eq!(tabs(&mgr, screen2), [wid(2), wid(3), wid(1)]);

        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(tabs(&mgr, screen1), [wid(1), wid(2), wid(3)]);

        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(tabs(&mgr, screen2), [wid(2), wid(3), wid(1)]);
    }

    #[test]
    fn it_culls_unmodified_layouts() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);

        // Set up the starting layout but do not modify it.
        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 40, 120)),
                (WindowId::new(pid, 2), rect(40, 0, 40, 120)),
                (WindowId::new(pid, 3), rect(80, 0, 40, 120)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        // Introduce new screen size.
        let screen2 = rect(0, 0, 1200, 1200);
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 400, 1200)),
                (WindowId::new(pid, 2), rect(400, 0, 400, 1200)),
                (WindowId::new(pid, 3), rect(800, 0, 400, 1200)),
            ],
            mgr.layout_sorted(space, screen2),
            "layout was not correctly scaled to new screen size"
        );

        // Change the layout for the second screen size.
        _ = mgr.handle_command(Some(space), &[space], MoveNode(Direction::Up));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 1200, 600)),
                (WindowId::new(pid, 2), rect(0, 600, 600, 600)),
                (WindowId::new(pid, 3), rect(600, 600, 600, 600)),
            ],
            mgr.layout_sorted(space, screen2),
        );

        // Switch back to the first size. We should see a downscaled
        // version of the modified layout.
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 120, 60)),
                (WindowId::new(pid, 2), rect(0, 60, 60, 60)),
                (WindowId::new(pid, 3), rect(60, 60, 60, 60)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        // Switch to a third size. We should see a scaled version of the same.
        let screen3 = rect(0, 0, 12, 12);
        _ = mgr.handle_event(SpaceExposed(space, screen3.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 12, 6)),
                (WindowId::new(pid, 2), rect(0, 6, 6, 6)),
                (WindowId::new(pid, 3), rect(6, 6, 6, 6)),
            ],
            mgr.layout_sorted(space, screen3),
        );

        // Modify the layout.
        _ = mgr.handle_command(Some(space), &[space], MoveNode(Direction::Left));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 6, 12)),
                (WindowId::new(pid, 2), rect(6, 0, 3, 12)),
                (WindowId::new(pid, 3), rect(9, 0, 3, 12)),
            ],
            mgr.layout_sorted(space, screen3),
        );

        // Switch back to the first size. We should see a scaled
        // version of the newly modified layout.
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 60, 120)),
                (WindowId::new(pid, 2), rect(60, 0, 30, 120)),
                (WindowId::new(pid, 3), rect(90, 0, 30, 120)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        // Modify the layout in the first size.
        _ = mgr.handle_command(Some(space), &[space], MoveNode(Direction::Right));

        // Switch back to the second screen size, then the first, then the
        // second again. Since the layout was modified in the second size, the
        // windows should go back to the way they were laid out then.
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 1200, 600)),
                (WindowId::new(pid, 2), rect(0, 600, 600, 600)),
                (WindowId::new(pid, 3), rect(600, 600, 600, 600)),
            ],
            mgr.layout_sorted(space, screen2),
        );
    }

    #[test]
    fn floating_windows() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let config = &Config::default();

        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));

        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // Make the first window float.
        _ = mgr.handle_command(Some(space), &[space], ToggleWindowFloating);
        let sizes: HashMap<_, _> = mgr
            .calculate_layout(space, screen1, config, Instant::now())
            .into_iter()
            .collect();
        assert_eq!(sizes[&WindowId::new(pid, 2)], rect(0, 0, 60, 120));
        assert_eq!(sizes[&WindowId::new(pid, 3)], rect(60, 0, 60, 120));

        // Toggle back to the tiled windows.
        let response = mgr.handle_command(Some(space), &[space], ToggleFocusFloating);
        assert_eq!(
            vec![WindowId::new(pid, 3), WindowId::new(pid, 2)],
            response.raise_windows
        );
        assert_eq!(Some(WindowId::new(pid, 2)), response.focus_window);
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }

        // Make the second window float.
        _ = mgr.handle_command(Some(space), &[space], ToggleWindowFloating);
        let sizes: HashMap<_, _> = mgr
            .calculate_layout(space, screen1, config, Instant::now())
            .into_iter()
            .collect();
        assert_eq!(sizes[&WindowId::new(pid, 3)], rect(0, 0, 120, 120));

        // Toggle back to tiled.
        let response = mgr.handle_command(Some(space), &[space], ToggleFocusFloating);
        assert_eq!(vec![WindowId::new(pid, 3)], response.raise_windows);
        assert_eq!(Some(WindowId::new(pid, 3)), response.focus_window);
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }

        // Toggle back to floating.
        let response = mgr.handle_command(Some(space), &[space], ToggleFocusFloating);
        assert_eq!(vec![WindowId::new(pid, 1)], response.raise_windows);
        assert_eq!(Some(WindowId::new(pid, 2)), response.focus_window);
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }
    }

    #[test]
    fn floating_windows_space_disabled() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let config = &Config::default();

        _ = mgr.handle_event(WindowFocused(vec![], WindowId::new(pid, 1), false));

        // Make the first window float.
        _ = mgr.handle_command(None, &[], ToggleWindowFloating);

        // Enable the space.
        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));

        let sizes: HashMap<_, _> = mgr
            .calculate_layout(space, screen1, config, Instant::now())
            .into_iter()
            .collect();
        assert_eq!(sizes[&WindowId::new(pid, 2)], rect(0, 0, 60, 120));
        assert_eq!(sizes[&WindowId::new(pid, 3)], rect(60, 0, 60, 120));

        // Toggle back to the tiled windows.
        let response = mgr.handle_command(Some(space), &[space], ToggleFocusFloating);
        let mut raised_windows = response.raise_windows;
        raised_windows.extend(response.focus_window);
        raised_windows.sort();
        assert_eq!(
            vec![WindowId::new(pid, 2), WindowId::new(pid, 3)],
            raised_windows
        );
        // This if let is kind of load bearing for this test: previously we
        // allowed passing None for the window id of this event, except we
        // did that in the test but not in production. This led to an uncaught
        // bug!
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }

        // Toggle back to floating.
        let response = mgr.handle_command(Some(space), &[space], ToggleFocusFloating);
        assert!(response.raise_windows.is_empty());
        assert_eq!(Some(WindowId::new(pid, 1)), response.focus_window);
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }
    }

    #[test]
    fn space_exposed_does_not_bury_focused_floating_window() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // With a tiled window focused, re-exposing the space (e.g. via mission
        // control) raises the tiled windows on top.
        let response = mgr.handle_event(SpaceExposed(space, screen1.size));
        assert!(!response.raise_windows.is_empty());

        // Float the focused window and re-expose the space. The floating window
        // must not be buried, so no tiled windows are raised over it.
        _ = mgr.handle_command(Some(space), &[space], ToggleWindowFloating);
        let response = mgr.handle_event(SpaceExposed(space, screen1.size));
        assert!(
            response.raise_windows.is_empty()
                || response.raise_windows.contains(&WindowId::new(pid, 1))
        );
    }

    #[test]
    fn it_adds_new_windows_behind_selection() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 5);

        let screen1 = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 5), false));
        _ = mgr.handle_command(Some(space), &[space], ToggleWindowFloating);
        _ = mgr.handle_command(Some(space), &[space], ToggleFocusFloating);
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_command(Some(space), &[space], Split(Orientation::Vertical));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 3), false));
        _ = mgr.handle_command(Some(space), &[space], MoveNode(Direction::Left));

        expect![[r#"
            ┌───────┬───────┬───────┐
            │ a1    │ a2    │ a4    │
            │       ├───────┤       │
            │       │ a3    │       │
            └───────┴───────┴───────┘
        "#]]
        .assert_eq(&mgr.scene(space, screen1).draw());

        // Add a new window when the left window is selected.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 6), win_info()));
        let scene = mgr.scene(space, screen1);
        scene.assert("a6").right_of("a1").left_of("a2").left_of("a3").same_size_as("a1");
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 6)));

        // Add a new window when the top middle is selected.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 6), win_info()));
        let scene = mgr.scene(space, screen1);
        scene.assert("a6").below("a2").above("a3").same_size_as("a2");
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 6)));

        // Same thing, but unfloat an existing window instead of making a new one.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 5), false));
        _ = mgr.handle_command(Some(space), &[space], ToggleWindowFloating);
        let scene = mgr.scene(space, screen1);
        scene.assert("a5").below("a2").above("a3").same_size_as("a2");
        _ = mgr.handle_command(Some(space), &[space], ToggleWindowFloating);

        // Add a new window when the bottom middle is selected.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 3), false));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 6), win_info()));
        let scene = mgr.scene(space, screen1);
        scene.assert("a6").below("a3").same_size_as("a3");
        scene.assert("a3").below("a2");
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 6)));

        // Add a new window when the right window is selected.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 4), false));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 6), win_info()));
        let scene = mgr.scene(space, screen1);
        scene.assert("a6").right_of("a4").same_size_as("a4");
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 6)));
    }

    #[test]
    fn add_remove_add() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, vec![]));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 1), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 3), win_info()));

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 3)));
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 1)));
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 2)));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 1), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 3), win_info()));

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );
    }

    #[test]
    fn resize_to_full_screen_and_back_preserves_layout() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, vec![]));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 1), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 3), win_info()));

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        _ = mgr.handle_event(WindowResized {
            wid: WindowId::new(pid, 2),
            old_frame: rect(100, 0, 100, 30),
            new_frame: screen1,
            screens: vec![(space, screen1)],
        });

        // Check that the other windows aren't resized (especially to zero);
        // otherwise, we will lose the layout state as we receive nonconforming
        // frame changed events.
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), screen1),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        _ = mgr.handle_event(WindowResized {
            wid: WindowId::new(pid, 2),
            old_frame: screen1,
            new_frame: rect(100, 0, 100, 30),
            screens: vec![(space, screen1)],
        });

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );
    }

    #[test]
    fn resize_to_system_full_screen_and_back_preserves_layout() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen1 = rect(0, 10, 300, 20);
        let screen1_full = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, vec![]));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 1), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 3), win_info()));

        let orig = vec![
            (WindowId::new(pid, 1), rect(0, 10, 100, 20)),
            (WindowId::new(pid, 2), rect(100, 10, 100, 20)),
            (WindowId::new(pid, 3), rect(200, 10, 100, 20)),
        ];
        assert_eq!(orig, mgr.layout_sorted(space, screen1));

        // Simulate a window going fullscreen on the current space.
        //
        // The leftmost window is better for testing because it passes the
        // "only resize in 2 directions" requirement.
        _ = mgr.handle_event(WindowResized {
            wid: WindowId::new(pid, 1),
            old_frame: rect(0, 10, 100, 20),
            new_frame: screen1_full,
            screens: vec![(space, screen1)],
        });

        _ = mgr.handle_event(WindowResized {
            wid: WindowId::new(pid, 1),
            old_frame: screen1_full,
            new_frame: rect(0, 10, 100, 20),
            screens: vec![(space, screen1)],
        });

        assert_eq!(orig, mgr.layout_sorted(space, screen1));
    }

    #[test]
    fn flip_between_screens() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        let screen2 = rect(300, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space1, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space2, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(
            space1,
            pid,
            vec![
                (WindowId::new(pid, 1), win_info()),
                (WindowId::new(pid, 2), win_info()),
            ],
        ));
        _ = mgr.handle_event(WindowsOnScreenUpdated(
            space2,
            pid,
            vec![
                (WindowId::new(pid, 3), win_info()),
                (WindowId::new(pid, 4), win_info()),
            ],
        ));
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 3), false));
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 1), false));

        // Test moving focus between screens.
        assert_eq!(
            mgr.handle_command(Some(space1), &[space1, space2], MoveFocus(Direction::Right))
                .focus_window,
            Some(WindowId::new(pid, 2))
        );
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 2), false));
        assert_eq!(
            mgr.handle_command(Some(space1), &[space1, space2], MoveFocus(Direction::Right))
                .focus_window,
            Some(WindowId::new(pid, 3))
        );
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 3), false));
        assert_eq!(
            mgr.handle_command(Some(space2), &[space1, space2], MoveFocus(Direction::Left))
                .focus_window,
            Some(WindowId::new(pid, 2))
        );
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 3), false));

        // Test moving a node between screens.
        _ = mgr.handle_command(Some(space1), &[space1, space2], MoveNode(Direction::Right));
        mgr.debug_tree(space2);
        assert_eq!(
            vec![(WindowId::new(pid, 1), rect(0, 0, 300, 30)),],
            mgr.layout_sorted(space1, screen1),
        );
        assert_eq!(
            vec![
                // Note that 2 is moved to the right of 3.
                (WindowId::new(pid, 2), rect(400, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(300, 0, 100, 30)),
                (WindowId::new(pid, 4), rect(500, 0, 100, 30)),
            ],
            mgr.layout_sorted(space2, screen2),
        );
        assert_eq!(Some(WindowId::new(pid, 2)), mgr.selected_window(space2));

        // Finally, test moving focus after moving the node.
        assert_eq!(
            mgr.handle_command(Some(space2), &[space1, space2], MoveFocus(Direction::Right))
                .focus_window,
            Some(WindowId::new(pid, 4))
        );
    }

    #[test]
    fn move_node_between_spaces_keeps_window_mapping_consistent() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        let screen2 = rect(300, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space1, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space2, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(
            space1,
            pid,
            vec![
                (WindowId::new(pid, 1), win_info()),
                (WindowId::new(pid, 2), win_info()),
            ],
        ));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space2, pid, vec![]));

        let moved = WindowId::new(pid, 2);
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], moved, false));

        // Move the selected window off the right edge of space1, into space2.
        _ = mgr.handle_command(Some(space1), &[space1, space2], MoveNode(Direction::Right));

        let windows_in = |mgr: &LayoutManager, space, screen| {
            mgr.layout_sorted(space, screen)
                .into_iter()
                .map(|(wid, _)| wid)
                .collect::<Vec<_>>()
        };
        assert!(!windows_in(&mgr, space1, screen1).contains(&moved));
        assert!(windows_in(&mgr, space2, screen2).contains(&moved));

        // The window <-> layout mapping must follow the node into space2. The
        // old move_node_after reparented the node but left this mapping pointing
        // at space1, so window_node lookups returned the wrong layout. This is
        // the long-standing bug this assertion guards against.
        assert_eq!(None, mgr.tree.window_node(mgr.layout(space1), moved));
        assert!(mgr.tree.window_node(mgr.layout(space2), moved).is_some());

        // A follow-up that resolves the window through its mapping now works.
        // Focusing it must select it in space2 (WindowFocused uses window_node),
        // and moving it left must carry it back to space1. With a stale mapping
        // the focus would miss and the window would never return to space1.
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], moved, false));
        _ = mgr.handle_command(Some(space2), &[space1, space2], MoveNode(Direction::Left));
        assert!(windows_in(&mgr, space1, screen1).contains(&moved));
        assert!(!windows_in(&mgr, space2, screen2).contains(&moved));
    }

    #[test]
    fn floating_window_space_change_stays_floating() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        let screen2 = rect(300, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space1, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space2, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space1, pid, make_windows(pid, 2)));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space2, pid, vec![]));

        // Float the first window on space1.
        let floated = WindowId::new(pid, 1);
        _ = mgr.handle_event(WindowFocused(vec![space1], floated, false));
        _ = mgr.handle_command(Some(space1), &[space1], ToggleWindowFloating);
        assert_eq!(BTreeSet::from([floated]), mgr.floating_windows_in_space(space1));

        // Drag the floating window onto space2.
        _ = mgr.handle_event(WindowSpaceChanged {
            wid: floated,
            added: Some(space2),
            removed: Some(space1),
            info: win_info(),
        });

        // It must remain floating, tracked under space2 and not space1. It must
        // not be tiled into either layout: the old handler called
        // add_window_after unconditionally, which pulled it into space2's tree.
        assert_eq!(BTreeSet::new(), mgr.floating_windows_in_space(space1));
        assert_eq!(BTreeSet::from([floated]), mgr.floating_windows_in_space(space2));
        let tiled = |mgr: &LayoutManager, space, screen| {
            mgr.layout_sorted(space, screen)
                .into_iter()
                .map(|(wid, _)| wid)
                .collect::<Vec<_>>()
        };
        assert!(!tiled(&mgr, space1, screen1).contains(&floated));
        assert!(!tiled(&mgr, space2, screen2).contains(&floated));
    }

    #[test]
    fn window_entering_a_space_for_the_first_time_is_classified() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));

        // A window that was off screen when we first saw it never went through
        // classification, so a space change is its first layout event.
        let nonstandard = WindowId::new(pid, 3);
        _ = mgr.handle_event(WindowSpaceChanged {
            wid: nonstandard,
            added: Some(space),
            removed: None,
            info: LayoutWindowInfo {
                is_standard: false,
                ..win_info()
            },
        });

        assert_eq!(
            BTreeSet::from([nonstandard]),
            mgr.floating_windows_in_space(space)
        );
        let tiled = mgr
            .layout_sorted(space, screen)
            .into_iter()
            .map(|(wid, _)| wid)
            .collect::<Vec<_>>();
        assert!(!tiled.contains(&nonstandard));
    }

    #[test]
    fn resize_band_covers_the_border_and_not_the_interior() {
        // The band is RESIZE_EDGE_THRESHOLD (8) wide on each side of the
        // border, so it reaches 92..108 around a left edge at x = 100.
        let frame = rect(100, 100, 200, 100);
        let cases = [
            ((200.0, 150.0), false, "the middle"),
            ((103.0, 150.0), true, "inside the left edge"),
            ((95.0, 150.0), true, "outside the left edge"),
            ((85.0, 150.0), false, "too far outside the left edge"),
            ((295.0, 150.0), true, "inside the right edge"),
            ((285.0, 150.0), false, "inside, past the right band"),
            ((200.0, 103.0), true, "inside the top edge"),
            ((200.0, 195.0), true, "inside the bottom edge"),
            ((103.0, 103.0), true, "the top left corner"),
        ];
        for ((x, y), expected, desc) in cases {
            assert_eq!(
                expected,
                is_in_resize_band(CGPoint::new(x, y), frame),
                "({x}, {y}) is {desc}"
            );
        }

        // A window narrower than the band has no interior to drag by.
        let sliver = rect(100, 100, 10, 100);
        assert!(is_in_resize_band(CGPoint::new(105.0, 150.0), sliver));
    }

    /// A resize comes back from the app as a new frame, so a scroll layout has
    /// to widen the column from the reported frame rather than the mouse.
    #[test]
    fn window_resized_widens_the_column_in_a_scroll_layout() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let config = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config);
        let space = SpaceId::new(1);
        let pid = 1;
        let screen = rect(0, 0, 1000, 1000);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));

        let frames = |mgr: &LayoutManager| -> HashMap<WindowId, CGRect> {
            mgr.calculate_layout(space, screen, &config, Instant::now())
                .into_iter()
                .collect()
        };
        let resized = WindowId::new(pid, 1);
        let old_frame = frames(&mgr)[&resized];
        let new_frame = CGRect::new(
            old_frame.origin,
            CGSize::new(old_frame.size.width + 100.0, old_frame.size.height),
        );

        _ = mgr.handle_event(WindowResized {
            wid: resized,
            old_frame,
            new_frame,
            screens: vec![(space, screen)],
        });

        let width = frames(&mgr)[&resized].size.width;
        assert!(
            (width - new_frame.size.width).abs() <= 1.0,
            "column should follow the resized frame, but was {width} \
             instead of {}",
            new_frame.size.width
        );
    }

    #[test]
    fn window_dragged_into_scroll_space_joins_a_column() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        mgr.set_config(&config_with_scroll(true, LayoutKind::Scroll));
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        let screen2 = rect(300, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space1, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space2, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space1, pid, make_windows(pid, 2)));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space2, pid, vec![]));
        assert_eq!(LayoutKind::Scroll, mgr.active_layout_kind(space2));

        // Drag a window from the scroll space1 into the scroll space2.
        let moved = WindowId::new(pid, 1);
        _ = mgr.handle_event(WindowSpaceChanged {
            wid: moved,
            added: Some(space2),
            removed: Some(space1),
            info: win_info(),
        });

        // In a scroll layout windows live inside column containers, never as a
        // direct child of the root. The old handler called add_window_after,
        // which dropped a bare window node directly under the root.
        let layout2 = mgr.layout(space2);
        let node = mgr.tree.window_node(layout2, moved).expect("window should be in space2");
        assert_ne!(
            Some(mgr.tree.root(layout2)),
            node.parent(mgr.tree.map()),
            "scroll-space window should be nested in a column, not under the root"
        );
    }

    #[test]
    fn focus_next_prev() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen = rect(0, 0, 1000, 1000);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(
            space,
            pid,
            vec![
                (WindowId::new(pid, 1), win_info()),
                (WindowId::new(pid, 2), win_info()),
                (WindowId::new(pid, 3), win_info()),
            ],
        ));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // Test FocusNext
        assert_eq!(
            mgr.handle_command(Some(space), &[space], FocusNext).focus_window,
            Some(WindowId::new(pid, 2))
        );
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));

        assert_eq!(
            mgr.handle_command(Some(space), &[space], FocusNext).focus_window,
            Some(WindowId::new(pid, 3))
        );
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 3), false));

        assert_eq!(
            mgr.handle_command(Some(space), &[space], FocusNext).focus_window,
            Some(WindowId::new(pid, 1))
        ); // wraparound
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // Test FocusPrev
        assert_eq!(
            mgr.handle_command(Some(space), &[space], FocusPrev).focus_window,
            Some(WindowId::new(pid, 3))
        ); // wraparound
    }

    #[test]
    fn resize_without_a_direction_grows_and_shrinks_either_window() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        let grow = Resize { direction: None, percent: 10.0 };
        let shrink = Resize {
            direction: None,
            percent: -10.0,
        };

        _ = mgr.handle_command(Some(space), &[space], grow.clone());
        mgr.scene(space, screen).assert("a1").wider_than("a2", 20.0);

        _ = mgr.handle_command(Some(space), &[space], shrink.clone());
        mgr.scene(space, screen).assert("a1").same_size_as("a2");

        // The last window has no neighbour on its far side. Growing it has to
        // take from the window before it rather than doing nothing.
        _ = mgr.handle_command(Some(space), &[space], MoveFocus(Direction::Right));
        _ = mgr.handle_command(Some(space), &[space], grow);
        mgr.scene(space, screen).assert("a2").wider_than("a1", 20.0);

        _ = mgr.handle_command(Some(space), &[space], shrink);
        mgr.scene(space, screen).assert("a1").same_size_as("a2");
    }

    #[test]
    fn resize_without_a_direction_takes_from_the_next_window() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);

        let screen = rect(0, 0, 900, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));

        // The middle window has a neighbour on both sides. It takes from the
        // one after it, leaving the window before it where it is.
        _ = mgr.handle_command(Some(space), &[space], Resize { direction: None, percent: 10.0 });
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 300, 100)),
                (WindowId::new(pid, 2), rect(300, 0, 390, 100)),
                (WindowId::new(pid, 3), rect(690, 0, 210, 100)),
            ],
            mgr.layout_sorted(space, screen),
        );
    }

    #[test]
    fn resize_without_a_direction_follows_the_container_axis() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 1);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // Stack the windows vertically, so growing means taller, not wider.
        _ = mgr.handle_command(Some(space), &[space], Split(Orientation::Vertical));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        _ = mgr.handle_command(Some(space), &[space], Resize { direction: None, percent: 10.0 });
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 60)),
                (WindowId::new(pid, 2), rect(0, 60, 100, 40)),
            ],
            mgr.layout_sorted(space, screen),
        );
    }

    #[test]
    fn move_node_on_a_container_focuses_its_selected_window() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);

        let screen = rect(0, 0, 300, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));

        //   +-----+-----+-----+
        //   |     |  2  |     |
        //   |  1  +-----+  3  |
        //   |     |  4  |     |
        //   +-----+-----+-----+
        _ = mgr.handle_command(Some(space), &[space], Split(Orientation::Vertical));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 4), win_info()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_command(Some(space), &[space], Ascend);

        //   +-----+-----+-----+
        //   |  2  |     |     |
        //   +-----+  1  |  3  |
        //   |  4  |     |     |
        //   +-----+-----+-----+
        let response = mgr.handle_command(Some(space), &[space], MoveNode(Direction::Left));
        assert_eq!(response.focus_window, Some(WindowId::new(pid, 2)));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(100, 0, 100, 100)),
                (WindowId::new(pid, 2), rect(0, 0, 100, 50)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 100)),
                (WindowId::new(pid, 4), rect(0, 50, 100, 50)),
            ],
            mgr.layout_sorted(space, screen),
        );

        // The requested focus of the window the container leads to keeps the
        // container selected, so the next move takes the whole container.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), true));
        let response = mgr.handle_command(Some(space), &[space], MoveNode(Direction::Right));
        assert_eq!(response.focus_window, Some(WindowId::new(pid, 2)));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 100)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 50)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 100)),
                (WindowId::new(pid, 4), rect(100, 50, 100, 50)),
            ],
            mgr.layout_sorted(space, screen),
        );

        // Any other focus of that window selects the window itself.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        let response = mgr.handle_command(Some(space), &[space], MoveNode(Direction::Down));
        assert_eq!(response.focus_window, Some(WindowId::new(pid, 2)));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 100)),
                (WindowId::new(pid, 2), rect(100, 50, 100, 50)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 100)),
                (WindowId::new(pid, 4), rect(100, 0, 100, 50)),
            ],
            mgr.layout_sorted(space, screen),
        );
    }

    #[test]
    fn it_resizes_windows_with_resize_command() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 50, 100)),
                (WindowId::new(pid, 2), rect(50, 0, 50, 100)),
            ],
            mgr.layout_sorted(space, screen),
        );

        _ = mgr.handle_command(
            Some(space),
            &[space],
            Resize {
                direction: Some(Direction::Right),
                percent: 10.0,
            },
        );
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 60, 100)),
                (WindowId::new(pid, 2), rect(60, 0, 40, 100)),
            ],
            mgr.layout_sorted(space, screen),
        );

        _ = mgr.handle_command(Some(space), &[space], MoveFocus(Direction::Right));
        _ = mgr.handle_command(
            Some(space),
            &[space],
            Resize {
                direction: Some(Direction::Left),
                percent: 10.0,
            },
        );
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 50, 100)),
                (WindowId::new(pid, 2), rect(50, 0, 50, 100)),
            ],
            mgr.layout_sorted(space, screen),
        );
    }

    #[test]
    fn it_arranges_windows_vertically_on_a_portrait_screen() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 300);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));

        mgr.scene(space, screen).assert("a1").above("a2").same_size_as("a2");
    }

    #[test]
    fn it_arranges_windows_horizontally_on_a_landscape_screen() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 300, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));

        mgr.scene(space, screen).assert("a1").left_of("a2").same_size_as("a2");
    }

    #[test]
    fn it_flips_the_container_with_toggle_orientation() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        mgr.scene(space, screen).assert("a1").left_of("a2").same_size_as("a2");

        // Side by side becomes stacked top to bottom.
        _ = mgr.handle_command(Some(space), &[space], ToggleOrientation);
        mgr.scene(space, screen).assert("a1").above("a2").same_size_as("a2");

        // Toggling again returns to the original layout.
        _ = mgr.handle_command(Some(space), &[space], ToggleOrientation);
        mgr.scene(space, screen).assert("a1").left_of("a2").same_size_as("a2");
    }

    #[test]
    fn toggle_orientation_keeps_a_group_a_group() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        _ = mgr.handle_command(Some(space), &[space], Group(Orientation::Horizontal));
        _ = mgr.handle_command(Some(space), &[space], ToggleOrientation);

        let layout = mgr.layout(space);
        let parent = mgr.tree.selection(layout).parent(mgr.tree.map()).unwrap();
        assert_eq!(ContainerKind::Stacked, mgr.tree.container_kind(parent));
    }

    #[test]
    fn it_evens_out_window_sizes_with_balance() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        _ = mgr.handle_command(
            Some(space),
            &[space],
            Resize {
                direction: Some(Direction::Right),
                percent: 20.0,
            },
        );
        mgr.scene(space, screen).assert("a1").wider_than("a2", 40.0);

        _ = mgr.handle_command(Some(space), &[space], Balance);
        mgr.scene(space, screen).assert("a1").left_of("a2").same_size_as("a2");
    }

    #[test]
    fn space_exposed_forces_tree_when_scroll_gate_disabled() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let config = config_with_scroll(false, LayoutKind::Scroll);
        mgr.set_config(&config);

        let space = SpaceId::new(1);
        _ = mgr.handle_event(SpaceExposed(space, rect(0, 0, 300, 200).size));

        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
    }

    #[test]
    fn change_layout_kind_noops_when_scroll_gate_disabled() {
        use LayoutCommand::*;
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config);

        let space = SpaceId::new(1);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, rect(0, 0, 400, 200).size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));
        _ = mgr.handle_command(Some(space), &[space], ChangeLayoutKind);

        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
    }

    #[test]
    fn active_scroll_layout_converts_to_tree_when_gate_disabled() {
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config_on = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config_on);

        let space = SpaceId::new(1);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, rect(0, 0, 500, 300).size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);

        let config_off = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config_off);

        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
    }

    #[test]
    fn next_layout_skips_scroll_when_gate_disabled() {
        use LayoutCommand::*;
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config_on = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config_on);

        let space = SpaceId::new(1);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, rect(0, 0, 500, 300).size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);

        _ = mgr.handle_command(Some(space), &[space], ChangeLayoutKind);
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);

        let config_off = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config_off);
        _ = mgr.handle_command(Some(space), &[space], NextLayout);

        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
    }

    #[test]
    fn scroll_wheel_is_ignored_when_scroll_gate_disabled() {
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config_on = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config_on);

        let space = SpaceId::new(1);
        let screen = rect(0, 0, 900, 600);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);

        let config_off = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config_off);
        let response = mgr.handle_scroll_wheel(space, -1.0, 0.0, false, ScrollPhase::None, &screen);
        assert!(response.raise_windows.is_empty());
        assert!(response.focus_window.is_none());
    }

    fn scroll_wheel_fixture(
        configure: impl FnOnce(&mut crate::config::ScrollConfig),
    ) -> (LayoutManager, SpaceId, CGRect) {
        use LayoutEvent::*;

        let mut config = Config::default();
        config.settings.experimental.scroll.enable = true;
        config.settings.default_layout_kind = LayoutKind::Scroll;
        configure(&mut config.settings.experimental.scroll);
        let mut mgr = LayoutManager::new_for_test();
        mgr.set_config(&Arc::new(config));

        let space = SpaceId::new(1);
        let screen = rect(0, 0, 900, 600);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);
        (mgr, space, screen)
    }

    // With 3 columns on a 900pt screen the wheel step is 300pt. A trackpad
    // gesture moves one column once the fingers travel 40pt at the default
    // sensitivity.
    fn trackpad(
        mgr: &mut LayoutManager,
        space: SpaceId,
        screen: &CGRect,
        delta: f64,
        phase: ScrollPhase,
    ) -> Option<WindowId> {
        _ = mgr.handle_scroll_wheel(space, delta, 0.0, true, phase, screen);
        mgr.selected_window(space)
    }

    #[test]
    fn mouse_wheel_notch_moves_one_column() {
        let (mut mgr, space, screen) = scroll_wheel_fixture(|_| {});
        _ = mgr.handle_scroll_wheel(space, -1.0, 0.0, false, ScrollPhase::None, &screen);
        assert_eq!(mgr.selected_window(space), Some(WindowId::new(1, 2)));
        _ = mgr.handle_scroll_wheel(space, 1.0, 0.0, false, ScrollPhase::None, &screen);
        assert_eq!(mgr.selected_window(space), Some(WindowId::new(1, 1)));
    }

    #[test]
    fn scroll_layout_columns_stay_on_a_screen_with_nonzero_origin() {
        use LayoutEvent::*;

        for origin_x in [1920, -1920] {
            let mut config = Config::default();
            config.settings.experimental.scroll.enable = true;
            config.settings.default_layout_kind = LayoutKind::Scroll;
            config.settings.animate = false;
            let config = Arc::new(config);
            let mut mgr = LayoutManager::new_for_test();
            mgr.set_config(&config);

            let space = SpaceId::new(1);
            let screen = rect(origin_x, 0, 900, 600);
            let pid = 1;
            _ = mgr.handle_event(SpaceExposed(space, screen.size));
            _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));

            let screen_left = screen.origin.x;
            let screen_right = screen_left + screen.size.width;
            for idx in [1, 3, 1] {
                _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, idx), false));
                mgr.update_viewport_for_focus(space, screen, &config, Instant::now());
                _ = mgr.handle_scroll_wheel(space, 0.0, 0.0, false, ScrollPhase::None, &screen);

                let frames = mgr.calculate_layout(space, screen, &config, Instant::now());
                let (_, focused) = frames
                    .iter()
                    .find(|(wid, _)| *wid == WindowId::new(pid, idx))
                    .expect("focused window has a frame");
                assert!(
                    focused.origin.x >= screen_left
                        && focused.origin.x + focused.size.width <= screen_right,
                    "origin {origin_x}, window {idx}: {focused:?} is outside the screen"
                );
                for (wid, frame) in &frames {
                    let left = frame.origin.x;
                    let right = left + frame.size.width;
                    assert!(
                        right >= screen_left - frame.size.width
                            && left <= screen_right + frame.size.width,
                        "origin {origin_x}: {wid:?} at {frame:?} is not next to its screen"
                    );
                }
            }
        }
    }

    #[test]
    fn two_scroll_layouts_animating_at_once_stay_on_their_own_screens() {
        use LayoutEvent::*;

        let mut config = Config::default();
        config.settings.experimental.scroll.enable = true;
        config.settings.default_layout_kind = LayoutKind::Scroll;
        config.settings.animate = true;
        let config = Arc::new(config);
        let mut mgr = LayoutManager::new_for_test();
        mgr.set_config(&config);

        // Monitors to the left and right of a primary one at [0, 1920].
        let screens = [
            (SpaceId::new(1), rect(-1920, 0, 1920, 1080), 1),
            (SpaceId::new(2), rect(1920, 0, 1920, 1080), 2),
        ];
        for &(space, screen, pid) in &screens {
            _ = mgr.handle_event(SpaceExposed(space, screen.size));
            _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 4)));
        }
        for &(space, screen, pid) in &screens {
            _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
            mgr.update_viewport_for_focus(space, screen, &config, Instant::now());
        }
        let start = Instant::now();
        assert!(!mgr.has_active_scroll_animation(start));
        for &(space, screen, pid) in &screens {
            _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 4), false));
            mgr.update_viewport_for_focus(space, screen, &config, start);
        }
        assert!(mgr.has_active_scroll_animation(start));

        for t in (0..=500).step_by(10) {
            let now = start + std::time::Duration::from_millis(t);
            for &(space, screen, pid) in &screens {
                let left = screen.origin.x;
                let right = left + screen.size.width;
                let (frames, _) = mgr.calculate_layout_and_groups(space, screen, &config, now);
                assert_eq!(frames.len(), 4);
                for (wid, frame) in frames {
                    assert_eq!(wid.pid, pid);
                    let (x, w) = (frame.origin.x, frame.size.width);
                    let on_screen = x + w > left && x < right;
                    let parked = x == left - w || x == right;
                    assert!(
                        on_screen || parked,
                        "{t} ms, screen at {left}: {wid:?} at {frame:?} is neither on \
                         its screen nor parked at its edge"
                    );
                }
            }
        }
        let end = start + std::time::Duration::from_millis(500);
        mgr.tick_viewports(end);
        assert!(!mgr.has_active_scroll_animation(end));
        for &(space, screen, pid) in &screens {
            let (frames, _) = mgr.calculate_layout_and_groups(space, screen, &config, end);
            let (_, focused) =
                frames.iter().find(|(wid, _)| *wid == WindowId::new(pid, 4)).unwrap();
            assert!(
                focused.origin.x >= screen.origin.x
                    && focused.origin.x + focused.size.width <= screen.origin.x + screen.size.width,
                "{focused:?} is not inside {screen:?}"
            );
        }
    }

    #[test]
    fn focus_scroll_starts_at_the_given_time() {
        use LayoutEvent::*;

        let mut config = Config::default();
        config.settings.experimental.scroll.enable = true;
        config.settings.default_layout_kind = LayoutKind::Scroll;
        config.settings.animate = true;
        let config = Arc::new(config);
        let mut mgr = LayoutManager::new_for_test();
        mgr.set_config(&config);

        let space = SpaceId::new(1);
        let screen = rect(0, 0, 1920, 1080);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, make_windows(1, 4)));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(1, 1), false));
        let start = Instant::now() + std::time::Duration::from_secs(10);
        mgr.update_viewport_for_focus(space, screen, &config, start);
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(1, 4), false));
        mgr.update_viewport_for_focus(space, screen, &config, start);

        let frame_of_4 = |mgr: &LayoutManager, now| {
            let (frames, _) = mgr.calculate_layout_and_groups(space, screen, &config, now);
            frames.into_iter().find(|(wid, _)| *wid == WindowId::new(1, 4)).unwrap().1
        };
        let end = start + std::time::Duration::from_secs(1);
        assert!(mgr.has_active_scroll_animation(start));
        assert!(!mgr.has_active_scroll_animation(end));
        assert_eq!(frame_of_4(&mgr, start).origin.x, 1920.0, "starts parked");
        let x = frame_of_4(&mgr, end).origin.x;
        assert!((x - 960.0).abs() < 0.5, "ends on screen, got {x}");
    }

    #[test]
    fn trackpad_gesture_moves_one_column_once_the_swipe_threshold_is_reached() {
        use ScrollPhase::*;
        let (mut mgr, space, screen) = scroll_wheel_fixture(|_| {});
        let w = |idx| Some(WindowId::new(1, idx));

        assert_eq!(trackpad(&mut mgr, space, &screen, 0.0, Began), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -20.0, Changed), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -19.0, Changed), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -1.0, Changed), w(2));
        // The rest of the gesture moves nothing.
        assert_eq!(trackpad(&mut mgr, space, &screen, -500.0, Changed), w(2));
        assert_eq!(trackpad(&mut mgr, space, &screen, 0.0, Ended), w(2));
        assert_eq!(trackpad(&mut mgr, space, &screen, 0.0, Began), w(2));
        assert_eq!(trackpad(&mut mgr, space, &screen, -40.0, Changed), w(3));
    }

    #[test]
    fn trackpad_scroll_threshold_scales_with_sensitivity() {
        use ScrollPhase::*;
        let (mut mgr, space, screen) = scroll_wheel_fixture(|c| c.scroll_sensitivity = 40.0);
        assert_eq!(
            trackpad(&mut mgr, space, &screen, -19.0, Changed),
            Some(WindowId::new(1, 1))
        );
        assert_eq!(
            trackpad(&mut mgr, space, &screen, -1.0, Changed),
            Some(WindowId::new(1, 2))
        );
    }

    #[test]
    fn trackpad_momentum_neither_scrolls_nor_accumulates() {
        use ScrollPhase::*;
        let (mut mgr, space, screen) = scroll_wheel_fixture(|_| {});
        let w = |idx| Some(WindowId::new(1, idx));

        assert_eq!(trackpad(&mut mgr, space, &screen, -30.0, Changed), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -1000.0, Momentum), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -1000.0, Momentum), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -9.0, Changed), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -1.0, Changed), w(2));
    }

    #[test]
    fn trackpad_gesture_start_resets_progress() {
        use ScrollPhase::*;
        let (mut mgr, space, screen) = scroll_wheel_fixture(|_| {});
        let w = |idx| Some(WindowId::new(1, idx));

        assert_eq!(trackpad(&mut mgr, space, &screen, -30.0, Changed), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, 0.0, Ended), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, 0.0, Began), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -30.0, Changed), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -10.0, Changed), w(2));
    }

    #[test]
    fn trackpad_threshold_does_not_depend_on_screen_width() {
        use ScrollPhase::*;
        let (mut mgr, space, _) = scroll_wheel_fixture(|_| {});
        let wide = rect(0, 0, 3000, 600);
        let w = |idx| Some(WindowId::new(1, idx));

        assert_eq!(trackpad(&mut mgr, space, &wide, -39.0, Changed), w(1));
        assert_eq!(trackpad(&mut mgr, space, &wide, -1.0, Changed), w(2));
    }

    #[test]
    fn trackpad_gesture_end_discards_leftover_progress() {
        use ScrollPhase::*;
        let (mut mgr, space, screen) = scroll_wheel_fixture(|_| {});
        let w = |idx| Some(WindowId::new(1, idx));

        assert_eq!(trackpad(&mut mgr, space, &screen, -30.0, Changed), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, 0.0, Ended), w(1));
        assert_eq!(trackpad(&mut mgr, space, &screen, -100.0, Changed), w(1));
    }

    #[test]
    fn trackpad_scroll_respects_invert_direction() {
        use ScrollPhase::*;
        let (mut mgr, space, screen) = scroll_wheel_fixture(|c| c.invert_scroll_direction = true);
        assert_eq!(
            trackpad(&mut mgr, space, &screen, 300.0, Changed),
            Some(WindowId::new(1, 2))
        );
        assert_eq!(
            trackpad(&mut mgr, space, &screen, 0.0, Began),
            Some(WindowId::new(1, 2))
        );
        assert_eq!(
            trackpad(&mut mgr, space, &screen, -300.0, Changed),
            Some(WindowId::new(1, 1))
        );
    }

    #[test]
    fn scroll_only_commands_noop_when_gate_disabled() {
        use LayoutCommand::*;
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config_on = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config_on);

        let space = SpaceId::new(1);
        let screen = rect(0, 0, 1000, 600);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);

        let config_off = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config_off);
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);

        let before = mgr.layout_sorted(space, screen);
        _ = mgr.handle_command(Some(space), &[space], CycleColumnWidth);
        _ = mgr.handle_command(Some(space), &[space], ToggleColumnTabbed);
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
        assert_eq!(mgr.layout_sorted(space, screen), before);
    }

    #[test]
    fn event_response_coalesce_downgrades_extra_focus_to_raise() {
        let response = EventResponse {
            frame_overrides: vec![],
            raise_windows: vec![WindowId::new(1, 1)],
            focus_window: Some(WindowId::new(1, 2)),
        }
        .coalesce(EventResponse {
            frame_overrides: vec![],
            raise_windows: vec![WindowId::new(1, 3)],
            focus_window: Some(WindowId::new(1, 4)),
        });

        assert_eq!(
            response.raise_windows,
            vec![
                WindowId::new(1, 1),
                WindowId::new(1, 3),
                WindowId::new(1, 4)
            ]
        );
        assert_eq!(response.focus_window, Some(WindowId::new(1, 2)));
    }

    /// R1-test: edge cases of `handle_scroll_wheel` for trackpad and wheel events.
    mod r1_scroll_wheel {
        use ScrollPhase::*;
        use pretty_assertions::assert_eq;
        use test_log::test;

        use super::*;
        use crate::config::ScrollConfig;

        // 900pt screen: with 3+ columns the wheel step is 300pt. A trackpad
        // gesture moves one column once the fingers travel 40pt at the
        // default sensitivity.
        fn fixture(
            windows: u32,
            configure: impl FnOnce(&mut ScrollConfig),
        ) -> (LayoutManager, SpaceId, CGRect) {
            use LayoutEvent::*;

            let mut config = Config::default();
            config.settings.experimental.scroll.enable = true;
            config.settings.default_layout_kind = LayoutKind::Scroll;
            configure(&mut config.settings.experimental.scroll);
            let mut mgr = LayoutManager::new_for_test();
            mgr.set_config(&Arc::new(config));

            let space = SpaceId::new(1);
            let screen = rect(0, 0, 900, 600);
            _ = mgr.handle_event(SpaceExposed(space, screen.size));
            _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, make_windows(1, windows)));
            _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(1, 1), false));
            assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);
            (mgr, space, screen)
        }

        fn w(idx: u32) -> Option<WindowId> {
            Some(WindowId::new(1, idx))
        }

        fn pad(
            mgr: &mut LayoutManager,
            space: SpaceId,
            screen: &CGRect,
            delta: f64,
            phase: ScrollPhase,
        ) -> Option<WindowId> {
            _ = mgr.handle_scroll_wheel(space, delta, 0.0, true, phase, screen);
            mgr.selected_window(space)
        }

        fn wheel(
            mgr: &mut LayoutManager,
            space: SpaceId,
            screen: &CGRect,
            delta: f64,
        ) -> Option<WindowId> {
            _ = mgr.handle_scroll_wheel(space, delta, 0.0, false, None, screen);
            mgr.selected_window(space)
        }

        fn assert_no_response(response: EventResponse) {
            assert!(response.focus_window.is_none());
            assert!(response.raise_windows.is_empty());
        }

        #[test]
        fn zero_sensitivity_trackpad_never_scrolls_and_keeps_progress_finite() {
            let (mut mgr, space, screen) = fixture(3, |c| c.scroll_sensitivity = 0.0);
            for _ in 0..50 {
                assert_eq!(pad(&mut mgr, space, &screen, -10_000.0, Changed), w(1));
            }
            let mut full = Config::default();
            full.settings.experimental.scroll.enable = true;
            full.settings.default_layout_kind = LayoutKind::Scroll;
            full.settings.experimental.scroll.scroll_sensitivity = 20.0;
            mgr.set_config(&Arc::new(full));
            assert_eq!(pad(&mut mgr, space, &screen, -39.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -1.0, Changed), w(2));
        }

        #[test]
        fn zero_sensitivity_mouse_wheel_still_moves_one_column_per_notch() {
            let (mut mgr, space, screen) = fixture(3, |c| c.scroll_sensitivity = 0.0);
            assert_eq!(wheel(&mut mgr, space, &screen, -1.0), w(2));
            assert_eq!(wheel(&mut mgr, space, &screen, -1.0), w(3));
            assert_eq!(wheel(&mut mgr, space, &screen, 1.0), w(2));
        }

        #[test]
        fn large_wheel_sensitivity_still_moves_one_column_per_notch() {
            let (mut mgr, space, screen) = fixture(5, |c| c.scroll_sensitivity = 100.0);
            assert_eq!(wheel(&mut mgr, space, &screen, -1.0), w(2));
            assert_eq!(wheel(&mut mgr, space, &screen, -3.0), w(3));
        }

        #[test]
        fn mouse_wheel_notch_after_partial_trackpad_swipe_moves_one_column() {
            let (mut mgr, space, screen) = fixture(3, |_| {});
            assert_eq!(pad(&mut mgr, space, &screen, 0.0, Began), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -250.0, Changed), w(2));
            // A partial swipe that does not reach the next column.
            assert_eq!(pad(&mut mgr, space, &screen, -200.0, Changed), w(2));
            assert_eq!(pad(&mut mgr, space, &screen, 0.0, Ended), w(2));

            assert_eq!(
                wheel(&mut mgr, space, &screen, 1.0),
                w(1),
                "one wheel notch must move one column regardless of leftover trackpad progress"
            );
        }

        #[test]
        fn huge_trackpad_delta_moves_at_most_16_columns() {
            let (mut mgr, space, screen) = fixture(20, |_| {});
            assert_eq!(pad(&mut mgr, space, &screen, -1.0e7, None), w(17));
            assert_eq!(pad(&mut mgr, space, &screen, 0.0, Began), w(17));
            assert_eq!(pad(&mut mgr, space, &screen, -39.0, Changed), w(17));
            assert_eq!(pad(&mut mgr, space, &screen, -1.0, Changed), w(18));
        }

        #[test]
        fn huge_non_discrete_wheel_delta_moves_at_most_16_columns() {
            let (mut mgr, space, screen) = fixture(20, |_| {});
            assert_eq!(wheel(&mut mgr, space, &screen, -1.0e9), w(17));
        }

        #[test]
        fn single_column_scroll_is_a_noop() {
            let (mut mgr, space, screen) = fixture(1, |_| {});
            for phase in [Began, Changed, Ended, None] {
                assert_no_response(
                    mgr.handle_scroll_wheel(space, -1000.0, 0.0, true, phase, &screen),
                );
            }
            assert_eq!(wheel(&mut mgr, space, &screen, -1.0), w(1));
            assert_eq!(wheel(&mut mgr, space, &screen, 1.0), w(1));
        }

        #[test]
        fn empty_scroll_layout_ignores_scroll_events() {
            use LayoutEvent::*;
            let mut config = Config::default();
            config.settings.experimental.scroll.enable = true;
            config.settings.default_layout_kind = LayoutKind::Scroll;
            let mut mgr = LayoutManager::new_for_test();
            mgr.set_config(&Arc::new(config));
            let space = SpaceId::new(1);
            let screen = rect(0, 0, 900, 600);
            _ = mgr.handle_event(SpaceExposed(space, screen.size));
            for (continuous, phase) in [(true, Began), (true, Changed), (false, None)] {
                assert_no_response(
                    mgr.handle_scroll_wheel(space, -1000.0, 0.0, continuous, phase, &screen),
                );
            }
        }

        #[test]
        fn zero_delta_phase_events_do_not_scroll() {
            let (mut mgr, space, screen) = fixture(3, |_| {});
            for phase in [Began, Changed, Changed, Ended, None, Momentum] {
                assert_eq!(pad(&mut mgr, space, &screen, 0.0, phase), w(1));
            }
            assert_eq!(pad(&mut mgr, space, &screen, 0.0, Began), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -39.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, 0.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -1.0, Changed), w(2));
        }

        #[test]
        fn began_with_movement_resets_progress_before_counting_its_delta() {
            let (mut mgr, space, screen) = fixture(3, |_| {});
            assert_eq!(pad(&mut mgr, space, &screen, -30.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -20.0, Began), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -19.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -1.0, Changed), w(2));
        }

        #[test]
        fn momentum_is_ignored_in_both_directions_and_for_wheel_events() {
            let (mut mgr, space, screen) = fixture(3, |_| {});
            assert_eq!(pad(&mut mgr, space, &screen, 0.0, Began), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -300.0, Changed), w(2));
            assert_eq!(pad(&mut mgr, space, &screen, 0.0, Ended), w(2));
            for delta in [-5000.0, 5000.0, -300.0, 300.0] {
                assert_eq!(pad(&mut mgr, space, &screen, delta, Momentum), w(2));
            }
            assert_no_response(mgr.handle_scroll_wheel(space, -1.0, 0.0, false, Momentum, &screen));
            assert_eq!(mgr.selected_window(space), w(2));
        }

        #[test]
        fn reversing_direction_within_a_gesture_cancels_progress() {
            let (mut mgr, space, screen) = fixture(3, |_| {});
            assert_eq!(pad(&mut mgr, space, &screen, -30.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, 30.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -39.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -1.0, Changed), w(2));
        }

        #[test]
        fn trackpad_invert_direction_applies_to_partial_progress() {
            let (mut mgr, space, screen) = fixture(3, |c| c.invert_scroll_direction = true);
            assert_eq!(pad(&mut mgr, space, &screen, 39.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, 1.0, Changed), w(2));
            assert_eq!(pad(&mut mgr, space, &screen, 0.0, Began), w(2));
            assert_eq!(pad(&mut mgr, space, &screen, -40.0, Changed), w(1));
        }

        #[test]
        fn wheel_invert_direction_flips_notches() {
            let (mut mgr, space, screen) = fixture(3, |c| c.invert_scroll_direction = true);
            assert_eq!(wheel(&mut mgr, space, &screen, 1.0), w(2));
            assert_eq!(wheel(&mut mgr, space, &screen, -1.0), w(1));
        }

        #[test]
        fn non_finite_deltas_do_not_panic_and_next_gesture_recovers() {
            for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                let (mut mgr, space, screen) = fixture(3, |_| {});
                _ = mgr.handle_scroll_wheel(space, bad, 0.0, true, Changed, &screen);
                _ = mgr.handle_scroll_wheel(space, bad, 0.0, false, None, &screen);
                _ = mgr.handle_scroll_wheel(space, bad, 0.0, true, Momentum, &screen);

                let start = pad(&mut mgr, space, &screen, 0.0, Began);
                let dir = if start == w(3) { 1.0 } else { -1.0 };
                assert_eq!(
                    pad(&mut mgr, space, &screen, dir * 30.0, Changed),
                    start,
                    "{bad}: progress must be reset by Began"
                );
                assert_ne!(
                    pad(&mut mgr, space, &screen, dir * 30.0, Changed),
                    start,
                    "{bad}: scrolling must work again after Began"
                );
            }
        }

        #[test]
        fn switching_space_mid_gesture_does_not_carry_progress() {
            use LayoutEvent::*;
            let (mut mgr, space, screen) = fixture(3, |_| {});
            let other = SpaceId::new(2);
            _ = mgr.handle_event(SpaceExposed(other, screen.size));
            _ = mgr.handle_event(WindowsOnScreenUpdated(other, 2, make_windows(2, 3)));
            _ = mgr.handle_event(WindowFocused(vec![other], WindowId::new(2, 1), false));
            let o = |idx| Some(WindowId::new(2, idx));
            assert_eq!(mgr.selected_window(other), o(1));

            assert_eq!(pad(&mut mgr, space, &screen, -30.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, other, &screen, -30.0, Changed), o(1));
            assert_eq!(mgr.selected_window(space), w(1));
            assert_eq!(pad(&mut mgr, other, &screen, -10.0, Changed), o(2));
        }

        #[test]
        fn layout_kind_change_mid_gesture_is_safe() {
            let (mut mgr, space, screen) = fixture(3, |_| {});
            assert_eq!(pad(&mut mgr, space, &screen, -30.0, Changed), w(1));

            _ = mgr.handle_command(Some(space), &[space], LayoutCommand::ChangeLayoutKind);
            assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
            assert_no_response(
                mgr.handle_scroll_wheel(space, -1000.0, 0.0, true, Changed, &screen),
            );

            _ = mgr.handle_command(Some(space), &[space], LayoutCommand::ChangeLayoutKind);
            assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);
            let start = pad(&mut mgr, space, &screen, 0.0, Began);
            let dir = if start == w(3) { 1.0 } else { -1.0 };
            assert_eq!(pad(&mut mgr, space, &screen, dir * 39.0, Changed), start);
            assert_ne!(pad(&mut mgr, space, &screen, dir * 1.0, Changed), start);
        }

        #[test]
        fn two_columns_use_the_same_trackpad_threshold() {
            let (mut mgr, space, screen) = fixture(2, |_| {});
            assert_eq!(pad(&mut mgr, space, &screen, -39.0, Changed), w(1));
            assert_eq!(pad(&mut mgr, space, &screen, -1.0, Changed), w(2));
        }

        #[test]
        fn scroll_disabled_ignores_trackpad() {
            let (mut mgr, space, screen) = fixture(3, |_| {});
            mgr.set_config(&config_with_scroll(false, LayoutKind::Scroll));
            assert_no_response(
                mgr.handle_scroll_wheel(space, -1000.0, 0.0, true, Changed, &screen),
            );
        }

        mod r2 {
            use pretty_assertions::assert_eq;
            use test_log::test;

            use super::*;

            #[test]
            fn gesture_end_counts_its_delta_before_discarding_leftover() {
                let (mut mgr, space, screen) = fixture(5, |_| {});
                assert_eq!(pad(&mut mgr, space, &screen, -30.0, Changed), w(1));
                assert_eq!(
                    pad(&mut mgr, space, &screen, -10.0, Ended),
                    w(2),
                    "the delta of Ended completes the column"
                );

                assert_eq!(pad(&mut mgr, space, &screen, 0.0, Began), w(2));
                assert_eq!(pad(&mut mgr, space, &screen, -30.0, Changed), w(2));
                assert_eq!(pad(&mut mgr, space, &screen, -9.0, Ended), w(2));
                assert_eq!(
                    pad(&mut mgr, space, &screen, -10.0, Changed),
                    w(2),
                    "leftover after Ended must be discarded"
                );
            }

            #[test]
            fn trackpad_swipe_per_column_is_40pt_times_20_over_sensitivity() {
                for (sensitivity, swipe) in [(10.0, 80.0), (40.0, 20.0), (100.0, 8.0)] {
                    let (mut mgr, space, screen) =
                        fixture(3, |c| c.scroll_sensitivity = sensitivity);
                    assert_eq!(
                        pad(&mut mgr, space, &screen, -(swipe - 1.0), Changed),
                        w(1),
                        "sensitivity {sensitivity}"
                    );
                    assert_eq!(
                        pad(&mut mgr, space, &screen, -1.0, Changed),
                        w(2),
                        "sensitivity {sensitivity}"
                    );
                }
            }

            #[test]
            fn nan_sensitivity_in_config_uses_default_trackpad_threshold() {
                let (mut mgr, space, screen) = fixture(3, |c| c.scroll_sensitivity = f64::NAN);
                assert_eq!(pad(&mut mgr, space, &screen, -39.0, Changed), w(1));
                assert_eq!(pad(&mut mgr, space, &screen, -1.0, Changed), w(2));
            }

            #[test]
            fn fast_wheel_uses_screen_column_step_not_trackpad_threshold() {
                // Non-discrete wheel deltas are scaled by the sensitivity (20)
                // and counted against the 300pt column step.
                let (mut mgr, space, screen) = fixture(3, |_| {});
                assert_eq!(wheel(&mut mgr, space, &screen, -12.5), w(1));
                assert_eq!(wheel(&mut mgr, space, &screen, -2.5), w(2));
            }

            #[test]
            fn gesture_start_without_prior_end_resets_progress() {
                let (mut mgr, space, screen) = fixture(3, |_| {});
                assert_eq!(pad(&mut mgr, space, &screen, -30.0, Changed), w(1));
                assert_eq!(pad(&mut mgr, space, &screen, 0.0, Began), w(1));
                assert_eq!(pad(&mut mgr, space, &screen, -30.0, Changed), w(1));
                assert_eq!(pad(&mut mgr, space, &screen, -10.0, Changed), w(2));
            }

            #[test]
            fn partial_reversal_subtracts_from_progress() {
                let (mut mgr, space, screen) = fixture(3, |_| {});
                assert_eq!(pad(&mut mgr, space, &screen, -30.0, Changed), w(1));
                assert_eq!(pad(&mut mgr, space, &screen, 10.0, Changed), w(1));
                assert_eq!(pad(&mut mgr, space, &screen, -19.0, Changed), w(1));
                assert_eq!(pad(&mut mgr, space, &screen, -1.0, Changed), w(2));
            }
        }

        /// F2: one swipe moves one column along the dominant axis. The numbers
        /// come from a recorded trace of a MacBook trackpad.
        mod f2 {
            use pretty_assertions::assert_eq;
            use test_log::test;

            use super::*;

            /// Five columns with the middle one selected.
            fn middle(
                configure: impl FnOnce(&mut ScrollConfig),
            ) -> (LayoutManager, SpaceId, CGRect) {
                let (mut mgr, space, screen) = fixture(5, configure);
                _ = mgr.handle_event(LayoutEvent::WindowFocused(
                    vec![space],
                    WindowId::new(1, 3),
                    false,
                ));
                assert_eq!(mgr.selected_window(space), w(3));
                (mgr, space, screen)
            }

            fn event(
                mgr: &mut LayoutManager,
                space: SpaceId,
                screen: &CGRect,
                (dx, dy): (f64, f64),
                continuous: bool,
                phase: ScrollPhase,
            ) -> Option<WindowId> {
                _ = mgr.handle_scroll_wheel(space, dx, dy, continuous, phase, screen);
                mgr.selected_window(space)
            }

            /// Sends a whole gesture: MayBegin and Began (both arrive as
            /// `Began`), `moves` as `Changed`, `Ended`, then momentum.
            fn gesture(
                mgr: &mut LayoutManager,
                space: SpaceId,
                screen: &CGRect,
                moves: &[(f64, f64)],
                momentum: (f64, f64),
            ) -> Option<WindowId> {
                event(mgr, space, screen, (0.0, 0.0), true, Began);
                event(mgr, space, screen, (0.0, 0.0), true, Began);
                for &delta in moves {
                    event(mgr, space, screen, delta, true, Changed);
                }
                event(mgr, space, screen, (0.0, 0.0), true, Ended);
                for _ in 0..10 {
                    let (mx, my) = momentum;
                    event(mgr, space, screen, (mx / 10.0, my / 10.0), true, Momentum);
                }
                mgr.selected_window(space)
            }

            /// `n` events that add up to `total`, with the remainder in the
            /// last one.
            fn split(total: (f64, f64), n: usize) -> Vec<(f64, f64)> {
                let step = ((total.0 / n as f64).trunc(), (total.1 / n as f64).trunc());
                let mut moves = vec![step; n - 1];
                moves.push((
                    total.0 - step.0 * (n - 1) as f64,
                    total.1 - step.1 * (n - 1) as f64,
                ));
                moves
            }

            #[test]
            fn split_adds_up() {
                let moves = split((-11.0, 238.0), 13);
                let sum = moves.iter().fold((0.0, 0.0), |a, m| (a.0 + m.0, a.1 + m.1));
                assert_eq!((moves.len(), sum), (13, (-11.0, 238.0)));
            }

            #[test]
            fn horizontal_swipes_from_the_trace_move_one_column_each() {
                let (mut mgr, space, screen) = middle(|_| {});
                assert_eq!(
                    gesture(&mut mgr, space, &screen, &split((85.0, 5.0), 13), (515.0, 0.0)),
                    w(2)
                );
                assert_eq!(
                    gesture(
                        &mut mgr,
                        space,
                        &screen,
                        &split((-249.0, 9.0), 13),
                        (-1518.0, 0.0)
                    ),
                    w(3)
                );
            }

            #[test]
            fn vertical_swipes_from_the_trace_move_one_column_each() {
                let (mut mgr, space, screen) = middle(|_| {});
                // Fingers up (negative dy with natural scrolling): next column.
                assert_eq!(
                    gesture(
                        &mut mgr,
                        space,
                        &screen,
                        &split((4.0, -177.0), 13),
                        (0.0, -600.0)
                    ),
                    w(4)
                );
                assert_eq!(
                    gesture(
                        &mut mgr,
                        space,
                        &screen,
                        &split((-11.0, 238.0), 13),
                        (0.0, 800.0)
                    ),
                    w(3)
                );
            }

            #[test]
            fn the_axis_is_chosen_by_total_travel_not_by_the_event() {
                let (mut mgr, space, screen) = middle(|_| {});
                // Every event has a non-zero dx, but the gesture is vertical.
                let moves = [(6.0, -1.0), (1.0, -20.0), (-1.0, -20.0)];
                assert_eq!(gesture(&mut mgr, space, &screen, &moves, (0.0, 0.0)), w(4));
            }

            #[test]
            fn swipe_shorter_than_40pt_does_not_scroll() {
                let (mut mgr, space, screen) = middle(|_| {});
                assert_eq!(
                    gesture(&mut mgr, space, &screen, &split((39.0, 20.0), 13), (900.0, 0.0)),
                    w(3)
                );
                assert_eq!(
                    gesture(
                        &mut mgr,
                        space,
                        &screen,
                        &split((-10.0, -39.0), 13),
                        (0.0, -900.0)
                    ),
                    w(3)
                );
                assert_eq!(
                    gesture(&mut mgr, space, &screen, &split((40.0, 0.0), 4), (0.0, 0.0)),
                    w(2)
                );
            }

            #[test]
            fn sensitivity_40_halves_the_swipe_and_0_disables_it() {
                let (mut mgr, space, screen) = middle(|c| c.scroll_sensitivity = 40.0);
                assert_eq!(
                    gesture(&mut mgr, space, &screen, &[(19.0, 0.0)], (0.0, 0.0)),
                    w(3)
                );
                assert_eq!(
                    gesture(&mut mgr, space, &screen, &[(20.0, 0.0)], (0.0, 0.0)),
                    w(2)
                );

                let (mut mgr, space, screen) = middle(|c| c.scroll_sensitivity = 0.0);
                assert_eq!(
                    gesture(&mut mgr, space, &screen, &[(1.0e6, 0.0)], (1.0e6, 0.0)),
                    w(3)
                );
                assert_eq!(event(&mut mgr, space, &screen, (0.0, 1.0e6), true, None), w(3));
            }

            #[test]
            fn may_begin_then_began_after_movement_starts_a_fresh_gesture() {
                let (mut mgr, space, screen) = middle(|_| {});
                assert_eq!(event(&mut mgr, space, &screen, (30.0, 0.0), true, Changed), w(3));
                assert_eq!(event(&mut mgr, space, &screen, (0.0, 0.0), true, Began), w(3));
                assert_eq!(event(&mut mgr, space, &screen, (0.0, 0.0), true, Began), w(3));
                assert_eq!(event(&mut mgr, space, &screen, (30.0, 0.0), true, Changed), w(3));
                assert_eq!(event(&mut mgr, space, &screen, (10.0, 0.0), true, Changed), w(2));
            }

            #[test]
            fn continuous_scroll_without_phases_moves_one_column_per_40pt() {
                let (mut mgr, space, screen) = fixture(5, |_| {});
                for _ in 0..10 {
                    event(&mut mgr, space, &screen, (0.0, -10.0), true, None);
                }
                assert_eq!(mgr.selected_window(space), w(3));
                // 20pt carried over.
                assert_eq!(event(&mut mgr, space, &screen, (-20.0, 0.0), true, None), w(4));
            }

            #[test]
            fn continuous_scroll_without_phases_uses_the_dominant_axis_of_each_event() {
                let (mut mgr, space, screen) = middle(|_| {});
                assert_eq!(event(&mut mgr, space, &screen, (-5.0, 39.0), true, None), w(3));
                assert_eq!(event(&mut mgr, space, &screen, (1.0, 0.5), true, None), w(2));
            }

            #[test]
            fn wheel_notch_on_either_axis_moves_one_column() {
                let (mut mgr, space, screen) = middle(|_| {});
                assert_eq!(event(&mut mgr, space, &screen, (0.0, -1.0), false, None), w(4));
                assert_eq!(event(&mut mgr, space, &screen, (0.0, 1.0), false, None), w(3));
                assert_eq!(event(&mut mgr, space, &screen, (-1.0, 0.0), false, None), w(4));
                assert_eq!(event(&mut mgr, space, &screen, (1.0, 0.0), false, None), w(3));
                assert_eq!(event(&mut mgr, space, &screen, (1.0, -3.0), false, None), w(4));
            }

            #[test]
            fn wheel_notch_ignores_leftover_continuous_progress() {
                let (mut mgr, space, screen) = middle(|_| {});
                assert_eq!(event(&mut mgr, space, &screen, (-39.0, 0.0), true, None), w(3));
                assert_eq!(event(&mut mgr, space, &screen, (1.0, 0.0), false, None), w(2));
            }

            #[test]
            fn invert_scroll_direction_flips_every_kind_of_event() {
                let (mut mgr, space, screen) = middle(|c| c.invert_scroll_direction = true);
                assert_eq!(event(&mut mgr, space, &screen, (0.0, -1.0), false, None), w(2));
                assert_eq!(event(&mut mgr, space, &screen, (1.0, 0.0), false, None), w(3));
                assert_eq!(
                    gesture(&mut mgr, space, &screen, &split((85.0, 5.0), 13), (515.0, 0.0)),
                    w(4)
                );
                assert_eq!(
                    gesture(
                        &mut mgr,
                        space,
                        &screen,
                        &split((4.0, -177.0), 13),
                        (0.0, -600.0)
                    ),
                    w(3)
                );
                assert_eq!(event(&mut mgr, space, &screen, (0.0, 40.0), true, None), w(4));
            }

            /// Edge cases of the gesture boundaries and the axis choice.
            mod edges {
                use pretty_assertions::assert_eq;
                use test_log::test;

                use super::*;

                fn pad2(
                    mgr: &mut LayoutManager,
                    space: SpaceId,
                    screen: &CGRect,
                    delta: (f64, f64),
                    phase: ScrollPhase,
                ) -> Option<WindowId> {
                    event(mgr, space, screen, delta, true, phase)
                }

                #[test]
                fn first_gesture_without_began_still_moves_only_one_column() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    assert_eq!(pad2(&mut mgr, space, &screen, (-39.0, 0.0), Changed), w(3));
                    assert_eq!(pad2(&mut mgr, space, &screen, (-1.0, 0.0), Changed), w(4));
                    assert_eq!(pad2(&mut mgr, space, &screen, (-500.0, 0.0), Changed), w(4));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, -500.0), Ended), w(4));
                }

                #[test]
                fn changed_after_ended_without_began_does_not_scroll() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    assert_eq!(
                        gesture(&mut mgr, space, &screen, &[(-10.0, 0.0)], (0.0, 0.0)),
                        w(3)
                    );
                    assert_eq!(pad2(&mut mgr, space, &screen, (-500.0, 0.0), Changed), w(3));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, -500.0), Changed), w(3));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, 0.0), Began), w(3));
                    assert_eq!(pad2(&mut mgr, space, &screen, (-40.0, 0.0), Changed), w(4));
                }

                #[test]
                fn ended_without_began_counts_its_delta_only_in_an_open_gesture() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, -40.0), Ended), w(4));
                    // The gesture is closed: a second Ended moves nothing.
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, -40.0), Ended), w(4));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, -40.0), Changed), w(4));
                }

                #[test]
                fn diagonal_swipe_at_45_degrees_uses_the_horizontal_axis() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    // Σ(40, −40): horizontal wins the tie, so previous column.
                    assert_eq!(
                        gesture(
                            &mut mgr,
                            space,
                            &screen,
                            &[(25.0, -25.0), (15.0, -15.0)],
                            (0.0, 0.0)
                        ),
                        w(2)
                    );
                    // Σ(−40, 40): next column.
                    assert_eq!(
                        gesture(&mut mgr, space, &screen, &[(-40.0, 40.0)], (0.0, 0.0)),
                        w(3)
                    );
                }

                #[test]
                fn axis_switches_when_the_other_axis_overtakes_mid_gesture() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    // Horizontal first, then a longer vertical travel.
                    assert_eq!(
                        gesture(
                            &mut mgr,
                            space,
                            &screen,
                            &[(35.0, 0.0), (0.0, -45.0)],
                            (0.0, 0.0)
                        ),
                        w(4)
                    );
                    // x passes 40 in the same event in which y overtakes it:
                    // Σ(41, −45) moves along y.
                    assert_eq!(
                        gesture(
                            &mut mgr,
                            space,
                            &screen,
                            &[(39.0, 0.0), (2.0, -45.0)],
                            (0.0, 0.0)
                        ),
                        w(5)
                    );
                }

                #[test]
                fn single_huge_event_moves_exactly_one_column() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    assert_eq!(
                        gesture(&mut mgr, space, &screen, &[(-1.0e6, 0.0)], (-1.0e7, 0.0)),
                        w(4)
                    );
                    assert_eq!(
                        gesture(&mut mgr, space, &screen, &[(0.0, 1.0e6)], (0.0, 1.0e7)),
                        w(3)
                    );
                    // The delta of Began itself.
                    assert_eq!(pad2(&mut mgr, space, &screen, (-1.0e6, 0.0), Began), w(4));
                    assert_eq!(pad2(&mut mgr, space, &screen, (-1.0e6, 0.0), Changed), w(4));
                }

                #[test]
                fn two_gestures_without_ended_move_one_column_each() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, 0.0), Began), w(3));
                    assert_eq!(pad2(&mut mgr, space, &screen, (-40.0, 0.0), Changed), w(4));
                    assert_eq!(pad2(&mut mgr, space, &screen, (-40.0, 0.0), Changed), w(4));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, 0.0), Began), w(4));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, 0.0), Began), w(4));
                    assert_eq!(pad2(&mut mgr, space, &screen, (-39.0, 0.0), Changed), w(4));
                    assert_eq!(pad2(&mut mgr, space, &screen, (-1.0, 0.0), Changed), w(5));
                }

                #[test]
                fn momentum_inside_an_open_gesture_is_ignored() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, 0.0), Began), w(3));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, -30.0), Changed), w(3));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, -1000.0), Momentum), w(3));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, -9.0), Changed), w(3));
                    assert_eq!(pad2(&mut mgr, space, &screen, (0.0, -1.0), Changed), w(4));
                }

                #[test]
                fn non_finite_vertical_delta_is_dropped_by_the_next_began() {
                    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                        let (mut mgr, space, screen) = middle(|_| {});
                        _ = pad2(&mut mgr, space, &screen, (0.0, bad), Changed);
                        let start = mgr.selected_window(space);
                        assert_eq!(
                            pad2(&mut mgr, space, &screen, (0.0, 0.0), Began),
                            start,
                            "{bad}"
                        );
                        let dir = if start == w(5) { 1.0 } else { -1.0 };
                        assert_eq!(
                            pad2(&mut mgr, space, &screen, (0.0, dir * 39.0), Changed),
                            start,
                            "{bad}"
                        );
                        assert_ne!(
                            pad2(&mut mgr, space, &screen, (0.0, dir * 1.0), Changed),
                            start,
                            "{bad}"
                        );
                    }
                }

                #[test]
                fn vertical_continuous_scroll_without_phases_is_proportional() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    assert_eq!(event(&mut mgr, space, &screen, (3.0, -80.0), true, None), w(5));
                    assert_eq!(event(&mut mgr, space, &screen, (-3.0, 39.0), true, None), w(5));
                    assert_eq!(event(&mut mgr, space, &screen, (0.0, 1.0), true, None), w(4));
                }

                #[test]
                fn wheel_notch_at_45_degrees_uses_the_horizontal_axis() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    assert_eq!(event(&mut mgr, space, &screen, (1.0, -1.0), false, None), w(2));
                    assert_eq!(event(&mut mgr, space, &screen, (-2.0, 2.0), false, None), w(3));
                }

                #[test]
                fn zero_wheel_delta_does_not_scroll() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    for delta in [(0.0, 0.0), (-0.0, 0.0), (0.0, -0.0)] {
                        assert_eq!(event(&mut mgr, space, &screen, delta, false, None), w(3));
                    }
                }

                #[test]
                fn vertical_gesture_with_horizontal_jitter_moves_along_y() {
                    let (mut mgr, space, screen) = middle(|_| {});
                    // Every event is horizontal-dominant, but dx cancels out:
                    // Σ(20, −45) is vertical.
                    let moves = [(20.0, -15.0), (-20.0, -15.0), (20.0, -15.0)];
                    assert_eq!(gesture(&mut mgr, space, &screen, &moves, (0.0, 0.0)), w(4));
                }

                #[test]
                fn invert_scroll_direction_flips_vertical_continuous_and_wheel() {
                    let (mut mgr, space, screen) = middle(|c| c.invert_scroll_direction = true);
                    assert_eq!(event(&mut mgr, space, &screen, (0.0, 1.0), false, None), w(4));
                    assert_eq!(event(&mut mgr, space, &screen, (0.0, -40.0), true, None), w(3));
                    assert_eq!(
                        gesture(&mut mgr, space, &screen, &split((-11.0, 238.0), 13), (0.0, 0.0)),
                        w(4)
                    );
                }
            }
        }
    }
}
