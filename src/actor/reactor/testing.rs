// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use accessibility_sys::pid_t;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::{Span, debug, info};

use super::{Event, Reactor, Record, Requested, TransactionId, animation};
use crate::actor::app::{AppThreadHandle, Request};
use crate::actor::layout::LayoutManager;
use crate::actor::reactor;
use crate::config::Config;
use crate::sys::app::{AppInfo, WindowInfo};
use crate::sys::geometry::SameAs;
use crate::sys::screen::{CoordinateConverter, SpaceId};
use crate::sys::window_server::{WindowId, WindowServerId, WindowServerInfo, WindowsOnScreen};
use crate::testing::scene::Scene;

impl Reactor {
    pub fn new_for_test(layout: LayoutManager) -> Reactor {
        let mut config = Config::default();
        config.settings.default_disable = false;
        config.settings.animate = false;
        let record = Record::new_for_test(tempfile::NamedTempFile::new().unwrap());
        let (group_indicators_tx, _) = crate::actor::channel();
        Reactor::new(Arc::new(config), layout, record, group_indicators_tx)
    }

    pub fn new_for_test_with_animation(
        layout: LayoutManager,
        animate: bool,
    ) -> (Reactor, tokio::sync::mpsc::UnboundedReceiver<animation::Message>) {
        let mut config = Config::default();
        config.settings.default_disable = false;
        config.settings.animate = animate;
        let record = Record::new_for_test(tempfile::NamedTempFile::new().unwrap());
        let (group_indicators_tx, _) = crate::actor::channel();
        let mut reactor = Reactor::new(Arc::new(config), layout, record, group_indicators_tx);
        let (tx, rx) = unbounded_channel();
        reactor.animation_tx = Some(tx);
        (reactor, rx)
    }

    /// Like [`Self::new_for_test_with_animation`], with an [`AnimationPump`]
    /// that forwards animations to the app channels.
    pub fn new_for_test_with_animation_pump(
        config: Config,
        layout: LayoutManager,
    ) -> (Reactor, AnimationPump) {
        let record = Record::new_for_test(tempfile::NamedTempFile::new().unwrap());
        let (group_indicators_tx, _) = crate::actor::channel();
        let mut reactor = Reactor::new(Arc::new(config), layout, record, group_indicators_tx);
        let (tx, rx) = unbounded_channel();
        reactor.animation_tx = Some(tx);
        let pump = AnimationPump {
            manager: animation::AnimationManager::new(),
            rx,
        };
        (reactor, pump)
    }

    pub fn handle_events(&mut self, events: Vec<Event>) {
        for event in events {
            self.handle_event(event);
        }
    }

    /// Handle an event at `now`, for a caller that keeps its own clock.
    pub fn handle_event_at_time(&mut self, event: Event, now: Instant) {
        self.handle_event_at(event, now);
    }

    /// Send raise requests to `tx`.
    pub fn set_raise_manager(&mut self, tx: crate::actor::raise::Sender) {
        self.raise_manager_tx = tx;
    }

    /// Return the window selected in the layout of `space`.
    pub fn selected_window(&mut self, space: SpaceId) -> Option<WindowId> {
        self.layout.selected_window(space)
    }

    /// Return the windows tiled on `space`.
    pub fn tiled_windows(&self, space: SpaceId) -> Vec<WindowId> {
        self.layout.tiled_windows(space)
    }
}

/// Runs the animation manager synchronously in tests.
pub struct AnimationPump {
    manager: animation::AnimationManager,
    rx: UnboundedReceiver<animation::Message>,
}

impl AnimationPump {
    /// Handles every pending message, running each animation to completion.
    pub fn pump(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            if self.manager.handle_message(message).is_some() {
                while self.manager.tick().is_some() {}
            }
        }
    }

    /// Pumps animations and simulates the apps until neither has more to do.
    pub fn settle(&mut self, reactor: &mut Reactor, apps: &mut Apps) {
        loop {
            self.pump();
            let requests = apps.tagged_requests();
            if requests.is_empty() && self.rx.is_empty() {
                break;
            }
            for event in apps.simulate_events_for_tagged_requests(requests) {
                reactor.handle_event(event);
            }
        }
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        // Replay the recorded data to make sure we can do so without crashing.
        if let Some(temp) = self.record.temp() {
            temp.as_file().flush().unwrap();
            println!("Replaying recorded data in {temp:?}:");
            if let Err(e) = reactor::replay(temp.path(), |_span, request| {
                info!(?request);
            }) {
                let persist_result = self.record.keep();
                println!("Persisting temp file: {:?}", persist_result);
                panic!("replay failed: {e}");
            }
        }
    }
}

/// The screen that [`one_screen`] reports.
pub const SCREEN: CGRect = CGRect {
    origin: CGPoint { x: 0., y: 0. },
    size: CGSize { width: 1000., height: 1000. },
};

/// Return a `ScreenParametersChanged` event for [`SCREEN`] showing `space`.
pub fn one_screen(space: impl Into<Option<SpaceId>>) -> Event {
    Screens::new().screen(SCREEN, space).event()
}

/// A builder for a `ScreenParametersChanged` event whose screens all have a
/// scale factor of 2.
#[derive(Default)]
pub struct Screens {
    frames: Vec<CGRect>,
    spaces: Vec<Option<SpaceId>>,
    on_screen: Vec<WindowServerInfo>,
}

impl Screens {
    pub fn new() -> Screens {
        Screens::default()
    }

    /// Add a screen showing `space`.
    pub fn screen(mut self, frame: CGRect, space: impl Into<Option<SpaceId>>) -> Screens {
        self.frames.push(frame);
        self.spaces.push(space.into());
        self
    }

    /// Set the windows the window server reports on screen, frontmost first.
    pub fn on_screen(mut self, on_screen: Vec<WindowServerInfo>) -> Screens {
        self.on_screen = on_screen;
        self
    }

    pub fn event(self) -> Event {
        Event::ScreenParametersChanged {
            scale_factors: vec![2.0; self.frames.len()],
            frames: self.frames,
            spaces: self.spaces,
            converter: CoordinateConverter::default(),
            on_screen: WindowsOnScreen::new(self.on_screen),
        }
    }
}

pub fn make_window(idx: usize) -> WindowInfo {
    WindowInfo {
        is_standard: true,
        is_resizable: true,
        title: format!("Window{idx}").into(),
        frame: CGRect::new(
            CGPoint::new(100.0 * f64::from(idx as u32), 100.0),
            CGSize::new(50.0, 50.0),
        ),
        // TODO: This is wrong and conflicts with windows from other apps.
        sys_id: Some(WindowServerId::new(idx as u32)),
        ax_role: String::new(),
        ax_subrole: None,
    }
}

pub fn make_windows(count: usize) -> Vec<WindowInfo> {
    (1..=count).map(make_window).collect()
}

type AppChannel = (
    UnboundedSender<(Span, Request)>,
    UnboundedReceiver<(Span, Request)>,
);

pub struct Apps {
    /// One request channel per app, so requests can be attributed to a pid.
    channels: BTreeMap<pid_t, AppChannel>,
    pub windows: BTreeMap<WindowId, WindowState>,
    /// The hidden state last requested with [`Request::SetHidden`], per app.
    pub hidden: BTreeMap<pid_t, bool>,
    /// Windows that were asked to unminimize, in order.
    pub unminimized: Vec<WindowId>,
}

#[derive(Default, PartialEq, Debug, Clone)]
pub struct WindowState {
    pub last_seen_txid: TransactionId,
    pub animating: bool,
    pub frame: CGRect,
    /// The last sized animation frame, which `EndWindowAnimation` applies
    /// again, as the app thread does.
    pub last_animation_frame: Option<CGRect>,
}

impl Apps {
    pub fn new() -> Apps {
        Apps {
            channels: BTreeMap::new(),
            windows: BTreeMap::new(),
            hidden: BTreeMap::new(),
            unminimized: Vec::new(),
        }
    }

    pub fn make_app(&mut self, pid: pid_t, windows: Vec<WindowInfo>) -> Vec<Event> {
        let frontmost = windows.first().map(|_| WindowId::new(pid, 1));
        self.make_app_with_opts(pid, windows, frontmost, false)
    }

    pub fn make_app_with_opts(
        &mut self,
        pid: pid_t,
        windows: Vec<WindowInfo>,
        main_window: Option<WindowId>,
        is_frontmost: bool,
    ) -> Vec<Event> {
        self.make_app_impl(pid, windows, main_window, is_frontmost, true)
    }

    pub fn make_app_without_ws_info(
        &mut self,
        pid: pid_t,
        windows: Vec<WindowInfo>,
        main_window: Option<WindowId>,
        is_frontmost: bool,
    ) -> Vec<Event> {
        self.make_app_impl(pid, windows, main_window, is_frontmost, false)
    }

    fn make_app_impl(
        &mut self,
        pid: pid_t,
        windows: Vec<WindowInfo>,
        main_window: Option<WindowId>,
        is_frontmost: bool,
        with_ws_info: bool,
    ) -> Vec<Event> {
        for (id, info) in (1..).map(|idx| WindowId::new(pid, idx)).zip(&windows) {
            self.windows.insert(
                id,
                WindowState {
                    frame: info.frame,
                    ..Default::default()
                },
            );
        }
        let (tx, _) = self.channels.entry(pid).or_insert_with(unbounded_channel);
        let handle = AppThreadHandle::new_for_test(tx.clone());
        let mut events = vec![];
        if with_ws_info {
            let ws_info: Vec<WindowServerInfo> = windows
                .iter()
                .filter_map(|info| {
                    Some(WindowServerInfo {
                        pid,
                        id: info.sys_id?,
                        layer: 0,
                        frame: info.frame,
                        spaces: vec![],
                    })
                })
                .collect();
            events.push(Event::WindowsOnScreenUpdated {
                pid: Some(pid),
                on_screen: WindowsOnScreen::new(ws_info),
            });
        }
        events.push(Event::ApplicationLaunched {
            pid,
            info: AppInfo {
                bundle_id: Some(format!("com.testapp{pid}")),
                localized_name: Some(format!("TestApp{pid}")),
                is_hidden: false,
            },
            handle,
            is_frontmost,
            main_window,
            visible_windows: (1..).map(|idx| WindowId::new(pid, idx)).zip(windows).collect(),
        });
        events
    }

    /// Return a [`Scene`] of `screen` with the frame of every window.
    pub fn scene(&self, screen: CGRect) -> Scene {
        Scene::of(screen, self.windows.iter().map(|(&wid, w)| (wid, w.frame)))
    }

    pub fn requests(&mut self) -> Vec<Request> {
        self.tagged_requests().into_iter().map(|(_, req)| req).collect()
    }

    /// Pending requests with the pid of the app they were sent to, grouped by
    /// app in pid order.
    pub fn tagged_requests(&mut self) -> Vec<(pid_t, Request)> {
        let mut requests = Vec::new();
        for (&pid, (_, rx)) in &mut self.channels {
            while let Ok((_, req)) = rx.try_recv() {
                requests.push((pid, req));
            }
        }
        requests
    }

    pub fn simulate_until_quiet(&mut self, reactor: &mut Reactor) {
        let mut requests = self.tagged_requests();
        while !requests.is_empty() {
            for event in self.simulate_events_for_tagged_requests(requests) {
                reactor.handle_event(event);
            }
            requests = self.tagged_requests();
        }
    }

    pub fn simulate_events(&mut self) -> Vec<Event> {
        let requests = self.tagged_requests();
        self.simulate_events_for_tagged_requests(requests)
    }

    /// Like [`Self::simulate_events_for_tagged_requests`], for requests whose app
    /// is unknown. Panics on requests that need the pid.
    pub fn simulate_events_for_requests(&mut self, requests: Vec<Request>) -> Vec<Event> {
        self.simulate(requests.into_iter().map(|req| (None, req)).collect())
    }

    pub fn simulate_events_for_tagged_requests(
        &mut self,
        requests: Vec<(pid_t, Request)>,
    ) -> Vec<Event> {
        self.simulate(requests.into_iter().map(|(pid, req)| (Some(pid), req)).collect())
    }

    fn simulate(&mut self, requests: Vec<(Option<pid_t>, Request)>) -> Vec<Event> {
        let mut events = vec![];
        let mut got_visible_windows = false;
        let mut terminated = Vec::new();
        for (pid, request) in requests {
            debug!(?request);
            // A terminated app answers nothing after Terminate. Requests with an
            // unknown app all count as the same app.
            if terminated.contains(&pid) {
                continue;
            }
            match request {
                Request::Terminate => terminated.push(pid),
                Request::GetVisibleWindows => {
                    // Only do this once per cycle, since we simulate responding
                    // from all apps.
                    if got_visible_windows {
                        continue;
                    }
                    got_visible_windows = true;
                    let mut app_windows = BTreeMap::<pid_t, Vec<WindowId>>::new();
                    for &wid in self.windows.keys() {
                        app_windows.entry(wid.pid).or_default().push(wid);
                    }
                    for (pid, windows) in app_windows {
                        events.push(Event::WindowsDiscovered {
                            pid,
                            new: vec![],
                            known_visible: windows,
                        });
                    }
                }
                Request::SetWindowFrame(wid, frame, txid) => {
                    let window = self.windows.entry(wid).or_default();
                    window.last_seen_txid = txid;
                    let old_frame = window.frame;
                    window.frame = frame;
                    if !window.animating && !old_frame.same_as(frame) {
                        events.push(Event::WindowFrameChanged(
                            wid,
                            frame,
                            txid,
                            Requested(true),
                            None,
                        ));
                    }
                }
                Request::AnimationFrame { wid, frame, set_size, txid } => {
                    // Like the app thread, skip a window that is gone.
                    let Some(window) = self.windows.get_mut(&wid) else {
                        continue;
                    };
                    window.last_seen_txid = txid;
                    let old_frame = window.frame;
                    if set_size {
                        window.frame = frame;
                        window.last_animation_frame = Some(frame);
                    } else {
                        window.frame.origin = frame.origin;
                    }
                    if !window.animating && !old_frame.same_as(window.frame) {
                        events.push(Event::WindowFrameChanged(
                            wid,
                            window.frame,
                            txid,
                            Requested(true),
                            None,
                        ));
                    }
                }
                Request::BeginWindowAnimation(wid) => {
                    let window = self.windows.entry(wid).or_default();
                    window.animating = true;
                    window.last_animation_frame = None;
                }
                Request::EndWindowAnimation(wid) => {
                    // Like the app thread, answer nothing for a window that is gone.
                    let Some(window) = self.windows.get_mut(&wid) else {
                        continue;
                    };
                    window.animating = false;
                    if let Some(frame) = window.last_animation_frame.take() {
                        window.frame = frame;
                    }
                    events.push(Event::WindowFrameChanged(
                        wid,
                        window.frame,
                        window.last_seen_txid,
                        Requested(true),
                        None,
                    ));
                }
                Request::FrameWritesDone(wid, txid) => {
                    events.push(Event::WindowSettled(wid, txid));
                }
                Request::CloseWindow(wid) => {
                    if self.windows.remove(&wid).is_some() {
                        events.push(Event::WindowDestroyed(wid));
                    }
                }
                Request::Raise(..) => todo!(),
                Request::WindowDestroyed(..) => todo!(),
                Request::SetHidden(hidden) => {
                    let pid = pid.expect("SetHidden needs the app pid; use tagged_requests");
                    self.hidden.insert(pid, hidden);
                    events.push(Event::ApplicationHiddenChanged(pid, hidden));
                }
                Request::Unminimize(wid) => self.unminimized.push(wid),
            }
        }
        debug!(?events);
        events
    }
}
