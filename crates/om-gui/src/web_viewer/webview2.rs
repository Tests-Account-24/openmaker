//! WebView2 child windows on the eframe thread. Creation needs the root
//! window handle, which we have at the end of the frame. Start hidden,
//! move the child to its own viewport and clip it before showing it.
//! Coordinates stay in physical pixels throughout.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use raw_window_handle::HasWindowHandle;
use winsafe::{HRGN, HWND, RECT};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{
    PageLoadEvent, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows,
};

use super::{allowed, Backend, Event, Geometry, MessageBudget, NativeParent, Navigation, ViewSpec};

/// Enumerate only winit windows of this UI thread. Keep the handles
/// returned by Windows instead of reconstructing them from integers.
fn parents() -> Vec<HWND> {
    let mut result = Vec::new();
    let _ = winsafe::EnumThreadWindows(winsafe::GetCurrentThreadId(), |hwnd| {
        if hwnd.GetClassName().is_ok_and(|name| name == "Window Class") {
            result.push(hwnd);
        }
        true
    });
    result
}

pub(super) fn windows() -> Vec<(isize, String)> {
    parents()
        .into_iter()
        .map(|w| (w.ptr() as isize, w.GetWindowText().unwrap_or_default()))
        .collect()
}

fn window(parent: NativeParent) -> Option<HWND> {
    let NativeParent::Win32(id) = parent else {
        return None;
    };
    parents().into_iter().find(|w| w.ptr() as isize == id)
}

// WebView2 runs initialization scripts in subframes too. Expose the
// FileMaker object only in the top document. The IPC receiver is the
// WebView's WebMessageReceived, never a frame's message receiver.
const BRIDGE: &str = r#"(function () {
  if (window !== window.top || window.FileMaker) return;
  const send = window.chrome.webview.postMessage.bind(window.chrome.webview);
  function encode(value, fallback) {
    return encodeURIComponent(value == null ? fallback : String(value));
  }
  function perform(script, parameter, option) {
    send("openmaker-perform-script&s=" + encode(script, "") +
         "&p=" + encode(parameter, "") + "&o=" + encode(option, "0"));
  }
  Object.defineProperty(window, "FileMaker", {
    value: Object.freeze({
      PerformScript: (script, parameter) => perform(script, parameter, "0"),
      PerformScriptWithOption: perform
    }), enumerable: true
  });
})();"#;

#[derive(Clone)]
struct Events {
    tx: Sender<(Event, u64)>,
    ctx: egui::Context,
}

impl Events {
    fn send(&self, event: Event) {
        if self.tx.send((event, 0)).is_ok() {
            self.ctx.request_repaint();
        }
    }
}

struct Page {
    web: WebView,
    child: HWND,
    generation: Rc<Cell<u64>>,
    loads: Rc<Loads>,
    issued: Instant,
    document: Rc<Cell<u64>>,
}

// Wry omits WebView2's navigation IDs. A cancelled request or the old
// document's last subresource can finish while a newer request is still
// waiting for its start or its response. Only report the page ready once
// both sets are empty, regardless of the order of the completions.
#[derive(Default)]
struct Loads {
    pending: Cell<usize>,
    running: Cell<usize>,
    before_content: Cell<bool>,
}

impl Loads {
    fn issue(&self) {
        self.pending.set(self.pending.get() + 1);
    }

    fn start(&self) {
        let pending = self.pending.get();
        self.pending.set(pending.saturating_sub(1));
        // Redirects repeat NavigationStarting before ContentLoading
        // without adding another completion.
        if pending != 0 || !self.before_content.get() {
            self.running.set(self.running.get() + 1);
        }
        self.before_content.set(true);
    }

    fn commit(&self) {
        self.before_content.set(false);
    }

    fn finish(&self) {
        self.running.set(self.running.get().saturating_sub(1));
        if self.running.get() == 0 {
            self.before_content.set(false);
        }
    }

    fn settle(&self) {
        self.pending.set(0);
    }

    fn idle(&self) -> bool {
        self.pending.get() == 0 && self.running.get() == 0
    }
}

#[test]
fn an_earlier_completion_cannot_make_the_next_page_callable() {
    // WebView2 traces from the Windows loopback probe. Each row is busy
    // until the final event, even past the same-document settle interval.
    let (issue, start, commit) = (Loads::issue, Loads::start, Loads::commit);
    let (finish, settle) = (Loads::finish, Loads::settle);
    let traces: &[&[fn(&Loads)]] = &[
        // Two requests before either start. The first is cancelled.
        &[issue, issue, start, finish, start, settle, commit, finish],
        // An image on the old page finishes before the new response.
        &[
            issue, start, commit, issue, start, finish, settle, commit, finish,
        ],
        // The new response is a 204. The old page's image finishes last.
        &[issue, start, commit, issue, start, finish, finish],
        // A redirect has a second start but only one completion.
        &[issue, start, start, commit, finish],
    ];
    for (case, trace) in traces.iter().enumerate() {
        let loads = Loads::default();
        for (n, event) in trace.iter().enumerate() {
            event(&loads);
            assert_eq!(
                loads.idle(),
                n + 1 == trace.len(),
                "trace {case}, event {n}"
            );
        }
    }
}

// As on macOS, allow a navigation that raises no load events to settle.
// Only the wait for NavigationStarting is bounded, never the network load.
const SETTLE: Duration = Duration::from_millis(250);

// Treat calculated literal HTML as a document. Navigating to it as a
// URL loses everything after a CSS hash and makes the entire page the
// source URI for script messages. Leave encoded URLs and fragments alone.
fn load(web: &WebView, url: &str) -> wry::Result<()> {
    if let Some((header, html)) = url.split_once(',') {
        if header.eq_ignore_ascii_case("data:text/html") && html.trim_start().starts_with('<') {
            // NavigateToString receives the payload after URL decoding.
            // A literal percent (such as a CSS width) stays intact.
            let decoded = percent_encoding::percent_decode_str(html).decode_utf8_lossy();
            if decoded.contains('\0') {
                return web.load_html(&decoded.replace('\0', "\u{fffd}"));
            }
            return web.load_html(&decoded);
        }
    }
    web.load_url(if allowed(url) && !url.contains('\0') {
        url
    } else {
        "about:blank"
    })
}

impl Page {
    fn place(&self, geometry: Geometry, visible: bool) -> Result<(), String> {
        if !visible || geometry.is_empty() {
            return self.web.set_visible(false).map_err(|e| e.to_string());
        }
        let [x, y, width, height] = geometry.frame;
        let [dx, dy, w, h] = geometry.content;
        // Keep the whole page at its original size while scrolling.
        // Windows takes ownership of a region only on success.
        let mut clip = HRGN::CreateRectRgn(RECT {
            left: -dx,
            top: -dy,
            right: width - dx,
            bottom: height - dy,
        })
        .map_err(|e| e.to_string())?;
        self.child
            .SetWindowRgn(&clip, true)
            .map_err(|e| e.to_string())?;
        let _ = clip.leak();
        self.web
            .set_bounds(wry::Rect {
                position: PhysicalPosition::new(x + dx, y + dy).into(),
                size: PhysicalSize::new(w as u32, h as u32).into(),
            })
            .map_err(|e| e.to_string())?;
        self.web.zoom(geometry.zoom).map_err(|e| e.to_string())?;
        self.web.set_visible(true).map_err(|e| e.to_string())
    }
}

struct Pending {
    view: u64,
    parent: NativeParent,
    spec: ViewSpec,
    commands: Vec<(u64, Navigation)>,
}

pub(super) struct WindowsBackend {
    pending: Vec<Pending>,
    pages: HashMap<u64, Page>,
    context: WebContext,
    events: Events,
    rx: Receiver<(Event, u64)>,
    budget: MessageBudget,
}

impl WindowsBackend {
    pub(super) fn new(ctx: &egui::Context) -> Self {
        let (tx, rx) = channel();
        let data = std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("OpenMaker")
            .join("WebView2");
        Self {
            pending: Vec::new(),
            pages: HashMap::new(),
            context: WebContext::new(Some(data)),
            events: Events {
                tx,
                ctx: ctx.clone(),
            },
            rx,
            budget: MessageBudget::default(),
        }
    }

    fn make(
        &mut self,
        view: u64,
        parent: NativeParent,
        spec: ViewSpec,
        root: &dyn HasWindowHandle,
    ) -> Result<Page, String> {
        let owner = window(parent).ok_or("the viewport has closed")?;
        let generation = Rc::new(Cell::new(0));
        let loads = Rc::new(Loads::default());
        let document = Rc::new(Cell::new(0_u64));
        let requested = generation.clone();
        let navigating = loads.clone();
        let committed = document.clone();
        let loading = loads.clone();
        let events = self.events.clone();
        let mut builder = WebViewBuilder::new_with_web_context(&mut self.context)
            .with_incognito(true)
            .with_devtools(false)
            .with_focused(false)
            .with_visible(false)
            .with_browser_accelerator_keys(false)
            .with_default_context_menus(false)
            .with_navigation_handler(move |url| {
                if !allowed(&url) {
                    return false;
                }
                // Downloads and HTTP 204 finish without ContentLoading.
                navigating.start();
                true
            })
            .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
            .with_download_started_handler(|_, _| false)
            .with_permission_handler(|_| wry::PermissionResponse::Deny)
            .with_on_page_load_handler(move |event, _| match event {
                PageLoadEvent::Started => {
                    loading.commit();
                    committed.set(committed.get().wrapping_add(1));
                    events.send(Event::LoadStarted {
                        view,
                        generation: requested.get(),
                    });
                }
                PageLoadEvent::Finished => {
                    loading.finish();
                    if loading.idle() {
                        events.send(Event::Loaded {
                            view,
                            generation: requested.get(),
                        });
                    }
                }
            });
        if spec.scripts {
            let budget = self.budget.clone();
            let events = self.events.clone();
            let current = document.clone();
            builder = builder
                .with_initialization_script(BRIDGE)
                .with_ipc_handler(move |request| {
                    let body = request.into_body();
                    if !budget.admit(&body) {
                        return;
                    }
                    let message = (Event::Message { view, body }, current.get());
                    match events.tx.send(message) {
                        Ok(()) => events.ctx.request_repaint(),
                        Err(e) => {
                            if let (Event::Message { body, .. }, _) = e.0 {
                                budget.release(&body);
                            }
                        }
                    }
                });
        }
        let web = builder.build_as_child(&root).map_err(|e| e.to_string())?;
        if NativeParent::of(&root).ok() != Some(parent) {
            web.reparent(owner.ptr() as isize)
                .map_err(|e| e.to_string())?;
        }
        let mut child = None;
        owner.EnumChildWindows(|w| {
            if w.ptr() == web.hwnd().0 {
                child = Some(w);
                return false;
            }
            true
        });
        let child = child.ok_or("WebView2 did not create a child window")?;
        if !spec.interactive {
            child.EnableWindow(false);
        }
        let page = Page {
            web,
            child,
            generation,
            loads,
            issued: Instant::now(),
            document,
        };
        page.place(spec.geometry, spec.visible)?;
        page.loads.issue();
        load(&page.web, &spec.url).map_err(|e| e.to_string())?;
        Ok(page)
    }
}

impl Backend for WindowsBackend {
    fn create(&mut self, view: u64, parent: NativeParent, spec: ViewSpec) {
        self.pending.push(Pending {
            view,
            parent,
            spec,
            commands: Vec::new(),
        });
    }

    fn flush(&mut self, root: &dyn HasWindowHandle) {
        for Pending {
            view,
            parent,
            spec,
            commands,
        } in std::mem::take(&mut self.pending)
        {
            let generation = commands.last().map_or(0, |c| c.0);
            match self.make(view, parent, spec, root) {
                Ok(page) => {
                    self.pages.insert(view, page);
                    for (id, command) in commands {
                        if !self.navigate(view, id, command) {
                            break;
                        }
                    }
                }
                Err(reason) => self.events.send(Event::Failed {
                    view,
                    generation,
                    reason,
                }),
            }
        }
    }

    fn place(&mut self, view: u64, geometry: Geometry, visible: bool) {
        if let Some(page) = self.pages.get(&view) {
            if let Err(reason) = page.place(geometry, visible) {
                let generation = page.generation.get();
                self.pages.remove(&view);
                self.events.send(Event::Failed {
                    view,
                    generation,
                    reason,
                });
            }
        } else if let Some(p) = self.pending.iter_mut().find(|p| p.view == view) {
            p.spec.geometry = geometry;
            p.spec.visible = visible;
        }
    }

    fn navigate(&mut self, view: u64, generation: u64, navigation: Navigation) -> bool {
        let Some(page) = self.pages.get_mut(&view) else {
            // Set Web Viewer can run before the frame first flushes.
            if let Some(p) = self.pending.iter_mut().find(|p| p.view == view) {
                p.commands.push((generation, navigation));
                return true;
            }
            return false;
        };
        page.generation.set(generation);
        let web = &page.web;
        if (matches!(navigation, Navigation::Back) && matches!(web.can_go_back(), Ok(false)))
            || (matches!(navigation, Navigation::Forward)
                && matches!(web.can_go_forward(), Ok(false)))
        {
            if page.loads.idle() {
                self.events.send(Event::Loaded { view, generation });
            }
            return true;
        }
        page.loads.issue();
        page.issued = Instant::now();
        self.events.ctx.request_repaint_after(SETTLE);
        let result = match navigation {
            Navigation::Load(url) => load(web, &url),
            Navigation::Reload => web.reload(),
            Navigation::Back => web.go_back(),
            Navigation::Forward => web.go_forward(),
        };
        if let Err(error) = result {
            self.pages.remove(&view);
            self.events.send(Event::Failed {
                view,
                generation,
                reason: error.to_string(),
            });
            return false;
        }
        true
    }

    fn evaluate(&mut self, view: u64, call: u64, script: String) -> bool {
        let Some(page) = self.pages.get(&view) else {
            return false;
        };
        let events = self.events.clone();
        if !page.loads.idle()
            || page
                .web
                .evaluate_script_with_callback(&script, move |result| {
                    events.send(Event::Evaluated { view, call, result });
                })
                .is_err()
        {
            self.events.send(Event::Evaluated {
                view,
                call,
                result: String::new(),
            });
        }
        true
    }

    fn destroy(&mut self, view: u64) {
        self.pending.retain(|p| p.view != view);
        self.pages.remove(&view);
    }

    fn release_focus(&mut self, parent: NativeParent) {
        if let (Some(focus), Some(owner)) = (HWND::GetFocus(), window(parent)) {
            if owner.IsChild(&focus) {
                owner.SetFocus();
            }
        }
    }

    fn poll(&mut self) -> Vec<Event> {
        for (&view, page) in &self.pages {
            let generation = page.generation.get();
            if page.loads.pending.get() != 0 {
                // A fragment change or a same-document history move can
                // skip both NavigationStarting and NavigationCompleted.
                let left = SETTLE.saturating_sub(page.issued.elapsed());
                if left.is_zero() {
                    page.loads.settle();
                    if page.loads.idle() {
                        self.events.send(Event::Loaded { view, generation });
                    }
                } else {
                    self.events.ctx.request_repaint_after(left);
                }
            }
        }
        self.rx
            .try_iter()
            .filter_map(|(event, document)| {
                if let Event::Message { view, body } = &event {
                    self.budget.release(body);
                    let page = self.pages.get(view)?;
                    if page.document.get() != document {
                        return None;
                    }
                }
                Some(event)
            })
            .collect()
    }
}
