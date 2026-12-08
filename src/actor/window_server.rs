// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::mem;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use objc2::MainThreadMarker;
use tracing::{debug, instrument, warn};

use crate::actor::app::{self, AppInfo, AppThreadHandle, Quiet, WindowInfo};
use crate::actor::{self, reactor, space_manager, wm_controller};
use crate::collections::HashMap;
pub use crate::sys::app::pid_t;
use crate::sys::event::MouseState;
use crate::sys::screen::{NSScreenInfo, ScreenCache, ScreenInfo, ScreenSpace, SpaceId};
use crate::sys::timer::Timer;
use crate::sys::window_server::{
    self as sys_ws, SkylightConnection, SkylightNotifier, WindowId, WindowServerId,
    WindowsOnScreen, kCGSWindowIsTerminated,
};

/// CGWindowLevel values for windows we care about. Everything else (e.g.
/// status bar items, screensavers, system overlays) is filtered out early.
const LAYER_NORMAL: i32 = 0; // kCGNormalWindowLevel
const LAYER_FLOATING: i32 = 3; // kCGFloatingWindowLevel
const LAYER_STATUS: i32 = 8; // kCGStatusWindowLevel (used by some panels)

/// How long after the windows of an app may have changed (it was hidden or
/// shown, or a window was moved to another space) to check the visible windows
/// again, in case the window server had not caught up at the first check.
const VISIBLE_WINDOWS_RECHECK_DELAY: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------------------
// WindowServer – off main thread
// ---------------------------------------------------------------------------

/// Actor that takes events from app actors and adds information from the window
/// server before sending them on to the Reactor via the SpaceManager.
pub struct WindowServer {
    screen_cache: ScreenCache,
    /// Window server IDs and layers currently visible on screen.
    visible_windows: Vec<(WindowServerId, i32)>,
    sm_tx: space_manager::Sender,
    wm_tx: wm_controller::Sender,
    skylight_tx: SkylightSender,
    /// Apps whose visible windows are checked again at `recheck_at`.
    recheck_pids: BTreeSet<pid_t>,
    /// When to check the visible windows again. Later changes share the
    /// pending recheck instead of postponing it.
    recheck_at: Option<Instant>,
    screen_config_retry_attempt: u8,
    screen_config_retry_pending: bool,
    /// The screen configuration last sent downstream.
    last_screen_config: Option<ScreenConfig>,
}

/// A screen configuration, along with the window order it was sent with.
#[derive(Clone, PartialEq)]
struct ScreenConfig {
    screens: Vec<ScreenInfo>,
    spaces: Vec<Option<ScreenSpace>>,
    visible: Vec<WindowServerId>,
}

#[derive(Debug)]
pub enum Event {
    // Sent by the NotificationCenter actor.
    /// Screen configuration changed. Carries NSScreenInfo gathered on the main thread.
    ScreenParametersChanged(Vec<NSScreenInfo>),
    /// A display snapshot requested after a transiently inconsistent update.
    RetryScreenParameters {
        attempt: u8,
        screens: Vec<NSScreenInfo>,
    },
    /// The active space changed.
    SpaceChanged,

    // Sent by the App actor.
    /// This is to work around a bug introduced in macOS Sequoia where
    /// kAXUIElementDestroyedNotification is not always sent correctly.
    ///
    /// See https://github.com/glide-wm/glide/issues/10.
    RegisterWindow(WindowServerId, WindowId, AppThreadHandle),
    /// A new window was created.
    WindowCreated(WindowId, WindowInfo, MouseState),
    /// The main window of an application changed.
    ApplicationMainWindowChanged(pid_t, Option<WindowId>, Quiet),
    /// A window was minimized or unminimized.
    WindowVisibilityChanged(WindowId),
    ApplicationLaunched {
        pid: pid_t,
        handle: AppThreadHandle,
        info: AppInfo,
        is_frontmost: bool,
        main_window: Option<WindowId>,
        visible_windows: Vec<(WindowId, WindowInfo)>,
    },
    /// Reactor event passthrough.
    ///
    /// All reactor events go through us so they reach the reactor in the
    /// correct order with respect to the other events above.
    ReactorEvent(reactor::Event),
    /// Sent by SpaceManager when it needs a fresh window list (e.g. after
    /// toggling a space or exiting expose).
    RequestSpaceRefresh,
    /// The windows of the app may have changed without a notification, e.g.
    /// after one was moved to another space. Checks the visible windows now and
    /// again shortly after.
    RecheckVisibleWindows(pid_t),
}

pub type Sender = actor::Sender<Event>;
pub type Receiver = actor::Receiver<Event>;

impl WindowServer {
    pub fn new(
        sm_tx: space_manager::Sender,
        wm_tx: wm_controller::Sender,
        skylight_tx: SkylightSender,
    ) -> Self {
        Self {
            screen_cache: ScreenCache::new(),
            visible_windows: vec![],
            sm_tx,
            wm_tx,
            skylight_tx,
            recheck_pids: BTreeSet::new(),
            recheck_at: None,
            screen_config_retry_attempt: 0,
            screen_config_retry_pending: false,
            last_screen_config: None,
        }
    }

    pub async fn run(mut self, mut events_rx: Receiver) {
        let mut recheck_timer = Timer::manual();
        loop {
            if let Some(at) = self.recheck_at {
                recheck_timer.set_next_fire(at.saturating_duration_since(Instant::now()));
            }
            tokio::select! {
                event = events_rx.recv() => {
                    let Some((span, event)) = event else { break };
                    let _span = span.entered();
                    self.on_event(event, Instant::now());
                }
                _ = recheck_timer.next(), if self.recheck_at.is_some() => {
                    self.run_due_recheck(Instant::now());
                }
            }
        }
    }

    #[instrument(skip(self))]
    pub(crate) fn on_event(&mut self, event: Event, now: Instant) {
        match event {
            Event::RegisterWindow(wsid, wid, tx) => {
                self.skylight_tx.send(SkylightRequest::TrackWindow(wsid, wid, tx));
            }
            Event::ScreenParametersChanged(ns_screens) => self.handle_screen_parameters(ns_screens),
            Event::RetryScreenParameters { attempt, screens } => {
                if !self.screen_config_retry_pending || attempt != self.screen_config_retry_attempt
                {
                    return;
                }
                self.screen_config_retry_pending = false;
                self.screen_config_retry_attempt += 1;
                self.handle_screen_parameters(screens);
            }
            Event::SpaceChanged | Event::RequestSpaceRefresh => {
                let current_spaces = self.screen_spaces();
                let on_screen = self.get_windows_for_spaces(&current_spaces);
                let spaces = self.send_current_spaces(current_spaces);
                self.sm_tx.send(space_manager::Event::SpaceChanged(spaces, on_screen));
            }
            Event::WindowCreated(wid, info, mouse_state) => {
                let pid = wid.pid;
                let server_info = info.sys_id.and_then(|wsid| self.get_window(wsid));
                self.send_reactor_event(reactor::Event::WindowCreated(
                    wid,
                    info,
                    mouse_state,
                    server_info,
                ));
                self.send_windows_on_screen_if_changed(Some(pid));
                self.send_reactor_event(reactor::Event::WindowBecameVisible(wid));
            }
            Event::ApplicationMainWindowChanged(pid, wid, quiet) => {
                self.send_windows_on_screen_if_changed(Some(pid));
                self.send_reactor_event(reactor::Event::ApplicationMainWindowChanged(
                    pid, wid, quiet,
                ));
            }
            Event::WindowVisibilityChanged(window_id) => {
                self.send_windows_on_screen_if_changed(Some(window_id.pid));
            }
            Event::ApplicationLaunched {
                pid,
                handle,
                info,
                is_frontmost,
                main_window,
                visible_windows,
            } => {
                let spaces = self.screen_spaces();
                let on_screen = self.get_windows_for_spaces(&spaces);
                self.send_reactor_event(reactor::Event::WindowsOnScreenUpdated {
                    pid: Some(pid),
                    on_screen,
                });
                self.send_reactor_event(reactor::Event::ApplicationLaunched {
                    pid,
                    handle,
                    info,
                    is_frontmost,
                    main_window,
                    visible_windows,
                });
            }
            Event::ReactorEvent(event) => {
                if let reactor::Event::ApplicationActivated(pid, _) = event {
                    self.send_windows_on_screen_if_changed(Some(pid));
                }
                let hidden_changed = match event {
                    reactor::Event::ApplicationHiddenChanged(pid, _) => Some(pid),
                    _ => None,
                };
                self.send_reactor_event(event);
                if let Some(pid) = hidden_changed {
                    self.recheck_visible_windows(pid, now);
                }
            }
            Event::RecheckVisibleWindows(pid) => self.recheck_visible_windows(pid, now),
        }
    }

    /// Checks the visible windows now, and once more
    /// `VISIBLE_WINDOWS_RECHECK_DELAY` after the first such call since the
    /// last recheck. Later calls do not postpone a scheduled recheck.
    fn recheck_visible_windows(&mut self, pid: pid_t, now: Instant) {
        self.send_windows_on_screen_if_changed(Some(pid));
        self.recheck_pids.insert(pid);
        self.recheck_at.get_or_insert(now + VISIBLE_WINDOWS_RECHECK_DELAY);
    }

    fn run_due_recheck(&mut self, now: Instant) {
        if !self.recheck_at.is_some_and(|at| at <= now) {
            return;
        }
        self.recheck_at = None;
        for pid in mem::take(&mut self.recheck_pids) {
            self.send_windows_on_screen_if_changed(Some(pid));
        }
    }

    #[cfg(not(test))]
    fn screen_spaces(&self) -> Vec<Option<ScreenSpace>> {
        self.screen_cache.get_current_spaces()
    }

    #[cfg(test)]
    fn screen_spaces(&self) -> Vec<Option<ScreenSpace>> {
        with_mock_system(|sys| sys.screen_spaces())
            .unwrap_or_else(|| MOCK_SCREEN_SPACES.with(|s| s.borrow().clone()))
            .into_iter()
            .map(|space| space.map(|id| ScreenSpace { id, fullscreen: false }))
            .collect()
    }

    fn handle_screen_parameters(&mut self, ns_screens: Vec<NSScreenInfo>) {
        let Some((screens, converter)) = self.screen_cache.update_screen_config(ns_screens) else {
            self.schedule_screen_config_retry();
            return;
        };
        self.screen_config_retry_attempt = 0;
        self.screen_config_retry_pending = false;

        // The system has been observed to send long runs of this notification
        // with no actual change; drop them here so the rest of the system never
        // sees them. The windows on screen have to be unchanged too: an
        // identical configuration is also reported after the system restacks
        // windows, and that is our cue to put them back. Compare the order
        // alone, so windows that are merely moving don't count as a change.
        let spaces = self.screen_spaces();
        let on_screen = self.get_windows_for_spaces(&spaces);
        let config = ScreenConfig {
            screens,
            spaces,
            visible: on_screen.visible.clone(),
        };
        if self.last_screen_config.as_ref() == Some(&config) {
            debug!("Screen configuration is unchanged");
            return;
        }
        self.last_screen_config = Some(config.clone());
        let ScreenConfig { screens, spaces, .. } = config;
        let spaces = self.send_current_spaces(spaces);

        self.sm_tx.send(space_manager::Event::ScreenParametersChanged {
            screens: screens.iter().map(|s| s.id).collect(),
            frames: screens.iter().map(|s| s.visible_frame).collect(),
            converter,
            spaces,
            scale_factors: screens.iter().map(|s| s.scale_factor).collect(),
            on_screen,
        });
    }

    /// Tells the Reactor which space each screen shows, before the space
    /// manager reports only the managed ones. Returns the space ids.
    fn send_current_spaces(&self, spaces: Vec<Option<ScreenSpace>>) -> Vec<Option<SpaceId>> {
        let ids = spaces
            .iter()
            .map(|space| space.filter(|space| !space.fullscreen).map(|space| space.id))
            .collect();
        self.send_reactor_event(reactor::Event::ScreenSpacesChanged(spaces));
        ids
    }

    fn schedule_screen_config_retry(&mut self) {
        const RETRY_DELAYS: [Duration; 3] = [
            Duration::from_millis(100),
            Duration::from_millis(250),
            Duration::from_millis(500),
        ];
        if self.screen_config_retry_pending {
            return;
        }
        let attempt = self.screen_config_retry_attempt;
        let Some(&delay) = RETRY_DELAYS.get(attempt as usize) else {
            warn!(attempt, "Giving up on inconsistent screen configuration");
            // Start over, so that the next inconsistent update gets its own
            // retries. Otherwise the counter stays exhausted until some later
            // update happens to succeed.
            self.screen_config_retry_attempt = 0;
            return;
        };
        self.screen_config_retry_pending = true;
        let wm_tx = self.wm_tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            _ = wm_tx.send((
                tracing::Span::none(),
                wm_controller::WmEvent::RefreshScreenParameters(attempt),
            ));
        });
    }

    /// Queries the window server for visible windows and sends a
    /// `WindowsOnScreenUpdated` event if the list or any window's layer changed.
    fn send_windows_on_screen_if_changed(&mut self, pid: Option<pid_t>) {
        let prev = mem::take(&mut self.visible_windows);
        let spaces = self.screen_spaces();
        let on_screen = self.get_windows_for_spaces(&spaces);
        if self.visible_windows != prev {
            self.send_reactor_event(reactor::Event::WindowsOnScreenUpdated { pid, on_screen });
        }
    }

    fn get_windows_for_spaces(&mut self, spaces: &[Option<ScreenSpace>]) -> WindowsOnScreen {
        let space_ids: Vec<SpaceId> = spaces
            .iter()
            .flatten()
            .filter(|space| !space.fullscreen)
            .map(|space| space.id)
            .collect();
        let windows: Vec<_> = self
            .query_windows_for_spaces(&space_ids)
            .into_iter()
            .filter(|w| matches!(w.layer, LAYER_NORMAL | LAYER_FLOATING | LAYER_STATUS))
            .collect();
        self.visible_windows = windows.iter().map(|w| (w.id, w.layer)).collect();
        WindowsOnScreen::new(windows)
    }

    #[cfg(not(test))]
    fn query_windows_for_spaces(&self, spaces: &[SpaceId]) -> Vec<sys_ws::WindowServerInfo> {
        sys_ws::get_windows_for_spaces(spaces)
    }

    #[cfg(test)]
    fn query_windows_for_spaces(&self, spaces: &[SpaceId]) -> Vec<sys_ws::WindowServerInfo> {
        with_mock_system(|sys| sys.windows_for_spaces(spaces)).unwrap_or_else(|| {
            MOCK_VISIBLE_WINDOWS.with(|w| {
                w.borrow()
                    .iter()
                    .filter(|win| win.spaces.iter().any(|s| spaces.contains(s)))
                    .cloned()
                    .collect()
            })
        })
    }

    #[cfg(not(test))]
    fn get_window(&self, wsid: WindowServerId) -> Option<sys_ws::WindowServerInfo> {
        sys_ws::get_window(wsid)
    }

    #[cfg(test)]
    fn get_window(&self, wsid: WindowServerId) -> Option<sys_ws::WindowServerInfo> {
        with_mock_system(|sys| sys.window(wsid)).unwrap_or_else(|| {
            MOCK_WINDOWS.with(|w| w.borrow().iter().find(|w| w.id == wsid).cloned())
        })
    }

    fn send_reactor_event(&self, event: reactor::Event) {
        self.sm_tx.send(space_manager::Event::ReactorEvent(event));
    }
}

// ---------------------------------------------------------------------------
// SkylightWatcher – main thread only
// ---------------------------------------------------------------------------

/// Watches for Skylight window-server events. Requires the main thread because
/// of `SkylightConnection`.
pub struct SkylightWatcher(Rc<RefCell<SkylightWatcherState>>);

struct SkylightWatcherState {
    connection: SkylightConnection,
    notifiers: Vec<SkylightNotifier>,
    weak_self: Weak<RefCell<Self>>,
    /// Registered windows (for SkyLight destruction tracking).
    registered_windows: HashMap<WindowServerId, (WindowId, AppThreadHandle)>,
}

/// Commands sent from the reactor-thread `WindowServer` to the main-thread
/// `SkylightWatcher`.
#[derive(Debug)]
pub enum SkylightRequest {
    TrackWindow(WindowServerId, WindowId, AppThreadHandle),
}

pub type SkylightSender = actor::Sender<SkylightRequest>;
pub type SkylightReceiver = actor::Receiver<SkylightRequest>;

impl SkylightWatcher {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self(Rc::new_cyclic(
            |weak_self: &Weak<RefCell<SkylightWatcherState>>| {
                let mut state = SkylightWatcherState {
                    connection: SkylightConnection::new(mtm),
                    notifiers: vec![],
                    weak_self: weak_self.clone(),
                    registered_windows: HashMap::default(),
                };
                state.register_callbacks();
                RefCell::new(state)
            },
        ))
    }

    pub async fn run(self, mut commands_rx: SkylightReceiver) {
        while let Some((span, command)) = commands_rx.recv().await {
            let _span = span.entered();
            let mut state = self.0.borrow_mut();
            state.on_command(command);
        }
    }
}

impl SkylightWatcherState {
    fn register_callbacks(&mut self) {
        self.register_callback(kCGSWindowIsTerminated, |this, wsid| {
            this.on_window_destroyed(wsid)
        });
    }

    fn register_callback(&mut self, event: u32, callback: fn(&mut Self, WindowServerId)) {
        let weak_self = self.weak_self.clone();
        let expected_event = event;
        let notifier = self
            .connection
            .on_event(event, move |callback_event, data| {
                if callback_event != expected_event {
                    return;
                }
                let wsid = WindowServerId(u32::from_ne_bytes(
                    data.try_into().expect("data should be a CGWindowID"),
                ));
                let Some(state) = weak_self.upgrade() else {
                    warn!("could not upgrade state in callback");
                    return;
                };
                callback(&mut state.borrow_mut(), wsid);
            })
            .expect("Initializing SkylightNotifier");
        self.notifiers.push(notifier);
    }

    fn on_command(&mut self, command: SkylightRequest) {
        match command {
            SkylightRequest::TrackWindow(wsid, wid, tx) => {
                debug!("Window registered: {wsid:?}");
                self.registered_windows.insert(wsid, (wid, tx));
                if let Err(e) = self.connection.add_window(wsid) {
                    warn!("Failed to update SkylightConnection window list: {e:?}");
                }
            }
        }
    }

    fn on_window_destroyed(&mut self, wsid: WindowServerId) {
        debug!("Window destroyed: {wsid:?}");
        let Some((wid, tx)) = self.registered_windows.remove(&wsid) else {
            return;
        };
        self.connection.on_window_destroyed(wsid);
        _ = tx.send(app::Request::WindowDestroyed(wid));
    }
}

#[cfg(test)]
pub(crate) trait MockWindowServer {
    fn screen_spaces(&self) -> Vec<Option<SpaceId>>;
    fn windows_for_spaces(&self, spaces: &[SpaceId]) -> Vec<sys_ws::WindowServerInfo>;
    fn window(&self, wsid: WindowServerId) -> Option<sys_ws::WindowServerInfo>;
}

#[cfg(test)]
thread_local! {
    static MOCK_SYSTEM: RefCell<Option<Rc<dyn MockWindowServer>>> = const { RefCell::new(None) };
    static MOCK_VISIBLE_WINDOWS: RefCell<Vec<sys_ws::WindowServerInfo>> = RefCell::new(vec![]);
    /// Windows returned by lookups by id, whether or not they are visible.
    static MOCK_WINDOWS: RefCell<Vec<sys_ws::WindowServerInfo>> = RefCell::new(vec![]);
    /// The space shown on each screen.
    static MOCK_SCREEN_SPACES: RefCell<Vec<Option<SpaceId>>> = RefCell::new(vec![]);
}

#[cfg(test)]
fn with_mock_system<R>(f: impl FnOnce(&dyn MockWindowServer) -> R) -> Option<R> {
    let sys = MOCK_SYSTEM.with(|s| s.borrow().clone())?;
    Some(f(&*sys))
}

#[cfg(test)]
pub(crate) struct MockGuard(Option<Rc<dyn MockWindowServer>>);

#[cfg(test)]
impl Drop for MockGuard {
    fn drop(&mut self) {
        MOCK_SYSTEM.with(|s| *s.borrow_mut() = self.0.take());
    }
}

/// Install a live window server mock on this thread until the returned guard is dropped.
#[cfg(test)]
#[must_use]
pub(crate) fn install_mock_window_server(mock: Rc<dyn MockWindowServer>) -> MockGuard {
    let prev = MOCK_SYSTEM.with(|s| s.borrow_mut().replace(mock));
    MockGuard(prev)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use test_log::test;

    use super::*;
    use crate::actor::{self, space_manager};
    use crate::sys::window_server::{WindowServerId, WindowServerInfo};

    fn wsid(id: u32) -> WindowServerId {
        WindowServerId::new(id)
    }

    fn make_window_on_space(id: u32, layer: i32, space: SpaceId) -> WindowServerInfo {
        WindowServerInfo {
            id: wsid(id),
            pid: 1,
            layer,
            frame: CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(100.0, 100.0)),
            spaces: vec![space],
        }
    }

    fn make_window(id: u32, layer: i32) -> WindowServerInfo {
        make_window_on_space(id, layer, SpaceId::new(1))
    }

    fn set_mock_windows(windows: Vec<WindowServerInfo>) {
        MOCK_SCREEN_SPACES.with(|s| *s.borrow_mut() = vec![Some(SpaceId::new(1))]);
        MOCK_VISIBLE_WINDOWS.with(|w| *w.borrow_mut() = windows);
    }

    fn set_mock_lookup_windows(windows: Vec<WindowServerInfo>) {
        MOCK_WINDOWS.with(|w| *w.borrow_mut() = windows);
    }

    struct TestHarness {
        ws: WindowServer,
        sm_rx: space_manager::Receiver,
        #[expect(dead_code)]
        skylight_rx: SkylightReceiver,
        now: Instant,
    }

    impl TestHarness {
        fn new() -> Self {
            let (sm_tx, sm_rx) = actor::channel();
            let (wm_tx, _wm_rx) = tokio::sync::mpsc::unbounded_channel();
            let (skylight_tx, skylight_rx) = actor::channel();
            let ws = WindowServer::new(sm_tx, wm_tx, skylight_tx);
            Self {
                ws,
                sm_rx,
                skylight_rx,
                now: Instant::now(),
            }
        }

        fn on_event(&mut self, event: Event) {
            self.ws.on_event(event, self.now);
        }

        /// Lets `delay` pass and runs the recheck if it is due.
        fn advance(&mut self, delay: Duration) {
            self.now += delay;
            self.ws.run_due_recheck(self.now);
        }

        fn drain_sm(&mut self) -> Vec<space_manager::Event> {
            let mut events = vec![];
            while let Ok((_, event)) = self.sm_rx.try_recv() {
                events.push(event);
            }
            events
        }
    }

    fn find_reactor_events(sm_events: &[space_manager::Event]) -> Vec<&reactor::Event> {
        sm_events
            .iter()
            .filter_map(|e| match e {
                space_manager::Event::ReactorEvent(re) => Some(re),
                _ => None,
            })
            .collect()
    }

    fn find_windows_on_screen_updated<'a>(
        reactor_events: &'a [&'a reactor::Event],
    ) -> Vec<&'a WindowsOnScreen> {
        reactor_events
            .iter()
            .filter_map(|e| match e {
                reactor::Event::WindowsOnScreenUpdated { on_screen, .. } => Some(on_screen),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn giving_up_on_screen_config_resets_the_retry_counter() {
        let mut h = TestHarness::new();
        // Pretend the retries for one inconsistent update are exhausted. This
        // takes the give-up branch, so no retry is scheduled.
        h.ws.screen_config_retry_attempt = 3;
        h.ws.schedule_screen_config_retry();
        assert!(!h.ws.screen_config_retry_pending);
        // The next inconsistent update should get its own retries rather than
        // giving up immediately.
        assert_eq!(h.ws.screen_config_retry_attempt, 0);
    }

    #[test]
    fn filters_irrelevant_layers() {
        set_mock_windows(vec![
            make_window(1, LAYER_NORMAL),   // 0 – keep
            make_window(2, LAYER_FLOATING), // 3 – keep
            make_window(3, LAYER_STATUS),   // 8 – keep
            make_window(4, 25),             // screensaver – filter
            make_window(5, -1),             // desktop – filter
        ]);

        let mut h = TestHarness::new();
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        let updates = find_windows_on_screen_updated(&reactor_events);

        assert_eq!(updates.len(), 1);
        let visible_ids: Vec<u32> = updates[0].visible.iter().map(|id| id.as_u32()).collect();
        assert_eq!(visible_ids, vec![1, 2, 3]);
    }

    #[test]
    fn no_event_when_visible_windows_unchanged() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);

        let mut h = TestHarness::new();
        // First call: visible_window_ids goes from [] to [1] – changed.
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 1);

        // Second call: visible_window_ids is still [1] – no change.
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 0);
    }

    #[test]
    fn event_sent_when_visible_windows_change() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);

        let mut h = TestHarness::new();
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        h.drain_sm();

        // Change the mock.
        set_mock_windows(vec![make_window(1, LAYER_NORMAL), make_window(2, LAYER_NORMAL)]);
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        let updates = find_windows_on_screen_updated(&reactor_events);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].visible.len(), 2);
    }

    #[test]
    fn window_created_sends_windows_on_screen_if_changed() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);

        let mut h = TestHarness::new();
        let wid = WindowId::new(1, 1);
        let info = WindowInfo {
            is_standard: true,
            title: String::new().into(),
            frame: CGRect::ZERO,
            sys_id: None,
            is_resizable: true,
            ax_role: "AXWindow".into(),
            ax_subrole: None,
        };
        h.on_event(Event::WindowCreated(wid, info, MouseState::Up));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);

        // Should have WindowCreated, WindowsOnScreenUpdated, WindowBecameVisible.
        assert!(reactor_events.iter().any(|e| matches!(e, reactor::Event::WindowCreated(..))));
        assert_eq!(find_windows_on_screen_updated(&reactor_events).len(), 1);
        assert!(
            reactor_events
                .iter()
                .any(|e| matches!(e, reactor::Event::WindowBecameVisible(_)))
        );
    }

    fn window_ids(on_screen: &WindowsOnScreen) -> Vec<u32> {
        on_screen.visible.iter().map(|id| id.as_u32()).collect()
    }

    #[test]
    fn fullscreen_screens_keep_positions_and_are_not_managed() {
        let fullscreen = SpaceId::new(1);
        let desktop = SpaceId::new(2);
        set_mock_windows(vec![
            make_window_on_space(1, LAYER_NORMAL, fullscreen),
            make_window_on_space(2, LAYER_NORMAL, desktop),
        ]);
        let spaces = vec![
            Some(ScreenSpace {
                id: fullscreen,
                fullscreen: true,
            }),
            None,
            Some(ScreenSpace { id: desktop, fullscreen: false }),
        ];
        let mut h = TestHarness::new();
        let on_screen = h.ws.get_windows_for_spaces(&spaces);
        assert_eq!(window_ids(&on_screen), [2]);
        assert_eq!(
            h.ws.send_current_spaces(spaces.clone()),
            [None, None, Some(desktop)]
        );
        let events = h.drain_sm();
        let [space_manager::Event::ReactorEvent(reactor::Event::ScreenSpacesChanged(current))] =
            events.as_slice()
        else {
            panic!("expected current screen spaces, got {events:?}");
        };
        assert_eq!(*current, spaces);
    }

    #[test]
    fn hiding_an_app_updates_the_visible_windows() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL), make_window(2, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        h.drain_sm();

        set_mock_windows(vec![make_window(2, LAYER_NORMAL)]);
        h.on_event(Event::ReactorEvent(reactor::Event::ApplicationHiddenChanged(
            1, true,
        )));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert!(
            matches!(
                reactor_events[..],
                [
                    reactor::Event::ApplicationHiddenChanged(1, true),
                    reactor::Event::WindowsOnScreenUpdated { pid: Some(1), .. },
                ]
            ),
            "{reactor_events:?}"
        );
        let updates = find_windows_on_screen_updated(&reactor_events);
        assert_eq!(window_ids(updates[0]), [2]);
    }

    fn shown(pid: pid_t) -> Event {
        Event::ReactorEvent(reactor::Event::ApplicationHiddenChanged(pid, false))
    }

    #[test]
    fn hidden_change_schedules_a_recheck() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        h.on_event(shown(1));
        assert_eq!(h.ws.recheck_at, Some(h.now + VISIBLE_WINDOWS_RECHECK_DELAY));
        h.drain_sm();

        set_mock_windows(vec![make_window(1, LAYER_NORMAL), make_window(2, LAYER_NORMAL)]);
        h.advance(VISIBLE_WINDOWS_RECHECK_DELAY - Duration::from_millis(1));
        assert!(find_reactor_events(&h.drain_sm()).is_empty(), "not due yet");
        h.advance(Duration::from_millis(1));
        assert_eq!(updated_pids(&h.drain_sm()), [Some(1)]);
        assert_eq!(h.ws.recheck_at, None);
    }

    #[test]
    fn a_burst_of_hidden_changes_is_rechecked_once() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        for i in 0..100 {
            h.on_event(Event::ReactorEvent(reactor::Event::ApplicationHiddenChanged(
                7,
                i % 2 == 0,
            )));
            h.now += Duration::from_millis(1);
        }
        h.drain_sm();
        assert_eq!(h.ws.recheck_pids, [7].into());

        set_mock_windows(vec![]);
        // The recheck is due a delay after the first change.
        h.advance(VISIBLE_WINDOWS_RECHECK_DELAY - Duration::from_millis(101));
        assert!(find_reactor_events(&h.drain_sm()).is_empty());
        h.advance(Duration::from_millis(1));
        assert_eq!(updated_pids(&h.drain_sm()), [Some(7)]);
        h.advance(VISIBLE_WINDOWS_RECHECK_DELAY);
        assert!(find_reactor_events(&h.drain_sm()).is_empty());
        assert!(h.ws.recheck_pids.is_empty());
    }

    #[test]
    fn a_long_series_of_hidden_changes_does_not_postpone_the_recheck() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        let start = h.now;
        let step = Duration::from_millis(100);
        let mut rechecks = vec![];
        for i in 0..20 {
            let scheduled = h.ws.recheck_at;
            h.on_event(Event::ReactorEvent(reactor::Event::ApplicationHiddenChanged(
                7,
                i % 2 == 0,
            )));
            if let Some(at) = scheduled {
                assert_eq!(h.ws.recheck_at, Some(at), "event {i} postponed the recheck");
            }
            h.drain_sm();
            // Another window appears, so each recheck reports a change.
            set_mock_windows(vec![
                make_window(1, LAYER_NORMAL),
                make_window(i + 2, LAYER_NORMAL),
            ]);
            h.advance(step);
            if !updated_pids(&h.drain_sm()).is_empty() {
                rechecks.push(h.now - start);
            }
        }
        // A series of 2 s is rechecked while it lasts.
        assert!(rechecks.len() >= 5, "{rechecks:?}");
        assert!(rechecks[0] <= 2 * VISIBLE_WINDOWS_RECHECK_DELAY, "{rechecks:?}");
        assert!(
            rechecks.windows(2).all(|w| w[1] - w[0] <= VISIBLE_WINDOWS_RECHECK_DELAY + step),
            "{rechecks:?}"
        );
    }

    #[test]
    fn recheck_request_checks_now_and_later() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        h.on_event(Event::RecheckVisibleWindows(3));
        assert_eq!(updated_pids(&h.drain_sm()), [Some(3)]);

        // The moved window reached the window server late.
        set_mock_windows(vec![make_window(1, LAYER_NORMAL), make_window(2, LAYER_NORMAL)]);
        h.advance(VISIBLE_WINDOWS_RECHECK_DELAY);
        assert_eq!(updated_pids(&h.drain_sm()), [Some(3)]);
    }

    #[test]
    fn recheck_sends_the_visible_windows_only_if_they_changed() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        h.on_event(shown(1));
        h.drain_sm();
        h.advance(VISIBLE_WINDOWS_RECHECK_DELAY);
        assert!(find_reactor_events(&h.drain_sm()).is_empty());

        // The shown app's window reached the window server late.
        h.on_event(shown(1));
        h.drain_sm();
        set_mock_windows(vec![make_window(1, LAYER_NORMAL), make_window(2, LAYER_NORMAL)]);
        h.advance(VISIBLE_WINDOWS_RECHECK_DELAY);
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        let updates = find_windows_on_screen_updated(&reactor_events);
        assert_eq!(updates.len(), 1);
        assert_eq!(window_ids(updates[0]), [1, 2]);
    }

    #[test]
    fn other_reactor_events_do_not_update_the_visible_windows() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        h.ws.visible_windows = vec![(wsid(1), LAYER_NORMAL)];
        h.on_event(Event::ReactorEvent(reactor::Event::ApplicationDeactivated(1)));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert_eq!(reactor_events.len(), 1);
        assert!(find_windows_on_screen_updated(&reactor_events).is_empty());
        assert_eq!(h.ws.recheck_at, None);
    }

    fn updated_pids(sm_events: &[space_manager::Event]) -> Vec<Option<pid_t>> {
        find_reactor_events(sm_events)
            .into_iter()
            .filter_map(|e| match e {
                reactor::Event::WindowsOnScreenUpdated { pid, .. } => Some(*pid),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn hidden_change_and_recheck_report_a_partial_update_for_the_app() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        h.on_event(Event::ReactorEvent(reactor::Event::ApplicationHiddenChanged(
            7, false,
        )));
        assert_eq!(updated_pids(&h.drain_sm()), [Some(7)]);

        set_mock_windows(vec![]);
        h.advance(VISIBLE_WINDOWS_RECHECK_DELAY);
        assert_eq!(updated_pids(&h.drain_sm()), [Some(7)]);
    }

    #[test]
    fn space_change_reports_the_current_spaces_before_the_space_change() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        for event in [Event::SpaceChanged, Event::RequestSpaceRefresh] {
            h.on_event(event);
            let sm_events = h.drain_sm();
            assert!(
                matches!(
                    sm_events[..],
                    [
                        space_manager::Event::ReactorEvent(reactor::Event::ScreenSpacesChanged(_)),
                        space_manager::Event::SpaceChanged(..),
                    ]
                ),
                "{sm_events:?}"
            );
        }
    }

    #[test]
    fn recheck_runs_once_on_the_timer_of_the_running_actor() {
        use crate::sys::executor::Executor;

        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let (sm_tx, mut sm_rx) = actor::channel();
        let (wm_tx, _wm_rx) = tokio::sync::mpsc::unbounded_channel();
        let (skylight_tx, _skylight_rx) = actor::channel();
        let ws = WindowServer::new(sm_tx, wm_tx, skylight_tx);
        let (ws_tx, ws_rx) = actor::channel();
        let mut updates = vec![];
        Executor::run(async {
            let drive = async {
                for _ in 0..5 {
                    ws_tx.send(Event::RecheckVisibleWindows(4));
                }
                Timer::sleep(Duration::from_millis(20)).await;
                let mut sm_events = vec![];
                while let Ok((_, event)) = sm_rx.try_recv() {
                    sm_events.push(event);
                }
                // Only the first immediate check found new windows.
                updates.push(updated_pids(&sm_events));

                // The window server catches up before the delayed check.
                set_mock_windows(vec![make_window(1, LAYER_NORMAL), make_window(2, LAYER_NORMAL)]);
                Timer::sleep(VISIBLE_WINDOWS_RECHECK_DELAY + Duration::from_millis(250)).await;
                let mut sm_events = vec![];
                while let Ok((_, event)) = sm_rx.try_recv() {
                    sm_events.push(event);
                }
                updates.push(updated_pids(&sm_events));
                drop(ws_tx);
            };
            tokio::join!(ws.run(ws_rx), drive);
        });
        assert_eq!(updates, [vec![Some(4)], vec![Some(4)]]);
    }

    #[test]
    fn hidden_change_without_a_window_change_sends_only_the_event() {
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        let mut h = TestHarness::new();
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        h.drain_sm();
        h.on_event(Event::ReactorEvent(reactor::Event::ApplicationHiddenChanged(
            1, true,
        )));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        assert!(
            matches!(
                reactor_events[..],
                [reactor::Event::ApplicationHiddenChanged(1, true)]
            ),
            "{reactor_events:?}"
        );
    }

    #[test]
    fn window_created_includes_server_info_for_offscreen_window() {
        set_mock_windows(vec![]);
        let mut server_info = make_window(5, LAYER_NORMAL);
        server_info.spaces = vec![SpaceId::new(2)];
        set_mock_lookup_windows(vec![server_info]);

        let mut h = TestHarness::new();
        let info = WindowInfo {
            is_standard: true,
            title: String::new().into(),
            frame: CGRect::ZERO,
            sys_id: Some(wsid(5)),
            is_resizable: true,
            ax_role: "AXWindow".into(),
            ax_subrole: None,
        };
        h.on_event(Event::WindowCreated(WindowId::new(1, 1), info, MouseState::Up));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);

        assert!(
            reactor_events.iter().any(|e| matches!(
                e,
                reactor::Event::WindowCreated(_, _, _, Some(info))
                    if info.id == wsid(5) && info.spaces == vec![SpaceId::new(2)]
            )),
            "{reactor_events:?}"
        );
    }

    #[test]
    fn layer_change_refreshes_on_main_window_change_and_activation() {
        let mut h = TestHarness::new();
        set_mock_windows(vec![make_window(1, -1)]);
        h.on_event(Event::WindowVisibilityChanged(WindowId::new(1, 1)));
        h.drain_sm();

        // Layer -1 -> 0 is detected on ApplicationMainWindowChanged.
        set_mock_windows(vec![make_window(1, LAYER_NORMAL)]);
        h.on_event(Event::ApplicationMainWindowChanged(
            1,
            Some(WindowId::new(1, 1)),
            Quiet::No,
        ));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        let updates = find_windows_on_screen_updated(&reactor_events);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].info[0].layer, LAYER_NORMAL);

        // A layer change with the same window IDs is detected on ApplicationActivated.
        set_mock_windows(vec![make_window(1, LAYER_FLOATING)]);
        h.on_event(Event::ReactorEvent(reactor::Event::ApplicationActivated(
            1,
            Quiet::No,
        )));
        let sm_events = h.drain_sm();
        let reactor_events = find_reactor_events(&sm_events);
        let updates = find_windows_on_screen_updated(&reactor_events);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].info[0].layer, LAYER_FLOATING);
    }

    #[test]
    fn space_refresh_queries_windows_for_reported_spaces() {
        struct SwitchingMock {
            active_space: Cell<SpaceId>,
            windows: Vec<WindowServerInfo>,
        }
        impl MockWindowServer for SwitchingMock {
            fn screen_spaces(&self) -> Vec<Option<SpaceId>> {
                // Return space 1, then simulate macOS switching to space 2
                // before the window query runs.
                let space = self.active_space.replace(SpaceId::new(2));
                vec![Some(space)]
            }
            fn windows_for_spaces(&self, spaces: &[SpaceId]) -> Vec<WindowServerInfo> {
                self.windows
                    .iter()
                    .filter(|w| w.spaces.iter().any(|s| spaces.contains(s)))
                    .cloned()
                    .collect()
            }
            fn window(&self, wsid: WindowServerId) -> Option<WindowServerInfo> {
                self.windows.iter().find(|w| w.id == wsid).cloned()
            }
        }

        let mock = Rc::new(SwitchingMock {
            active_space: Cell::new(SpaceId::new(1)),
            windows: vec![
                make_window_on_space(10, LAYER_NORMAL, SpaceId::new(1)),
                make_window_on_space(20, LAYER_NORMAL, SpaceId::new(2)),
            ],
        });
        let _guard = install_mock_window_server(mock);

        let mut h = TestHarness::new();
        h.on_event(Event::RequestSpaceRefresh);
        let sm_events = h.drain_sm();
        let [
            space_manager::Event::ReactorEvent(reactor::Event::ScreenSpacesChanged(_)),
            space_manager::Event::SpaceChanged(spaces, on_screen),
        ] = sm_events.as_slice()
        else {
            panic!("expected SpaceChanged, got {sm_events:?}");
        };
        assert_eq!(*spaces, vec![Some(SpaceId::new(1))]);
        assert_eq!(on_screen.visible, vec![wsid(10)]);
    }
}
