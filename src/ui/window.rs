#![allow(unused_imports)]
mod actions;
mod render;
mod results;
mod search;
mod status;
use crate::ui::{
    appearance,
    client::{Client, Failure, Kind, Page, Row, Status},
    engine::{Connection, Engine},
};
use gpui_kit::{base::Disableable as _, prelude::FluentBuilder as _};
use gpui_kit::{
    component::{
        ActiveTheme, Icon, IconName, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu, PopupMenu, PopupMenuItem},
        progress::Progress,
        table::{Column, DataTable, TableDelegate, TableEvent, TableState},
    },
    *,
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};


pub(crate) use actions::*;
pub(crate) use results::Results;

pub(crate) const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
pub(crate) const DEBOUNCE: Duration = Duration::from_millis(150);
pub(crate) const STATUS_INTERVAL: Duration = Duration::from_millis(400);
pub(crate) const CACHED_RESULT_ROWS: usize = 6_000;
pub(crate) const GUTTER: f32 = 16.;
pub(crate) const TITLE_HEIGHT: f32 = 40.;
pub(crate) const SEARCH_HEIGHT: f32 = 38.;
pub(crate) const HEADER_HEIGHT: f32 = 32.;
pub(crate) const ROW_HEIGHT: f32 = 37.;
pub(crate) const FOOTER_HEIGHT: f32 = 34.;
pub(crate) const APP_ICON: &[u8] = include_bytes!("diskseek-icon.svg");
pub(crate) const FILTER_ICON: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="M3.6 5.2h12.8M5.8 10h8.4m-5.9 4.8h3.4" fill="none" stroke="black" stroke-width="1.55" stroke-linecap="round"/></svg>"#;


pub struct SearchWindow {
    client: Option<Client>,
    input: Entity<InputState>,
    table: Entity<TableState<Results>>,
    status: Option<Status>,
    connection_error: Option<String>,
    starting: bool,
    rescanning: bool,
    retry_engine: Arc<AtomicBool>,
    search_error: Option<String>,
    query: String,
    kind: Kind,
    app_icon: Option<Arc<RenderImage>>,
    total: Option<u64>,
    cursor: Option<String>,
    result_fresh: Option<bool>,
    revision: u64,
    pending: bool,
    busy: bool,
    debounce: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl SearchWindow {
    /// 构造空状态提示。
    pub fn new(
        client: Result<Client, Failure>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (client, connection_error) = match client {
            Ok(client) => (Some(client), None),
            Err(error) => (None, Some(error.message)),
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("搜索文件或文件夹"));
        let owner = cx.entity().downgrade();
        let width = window.viewport_size().width;
        let table = cx
            .new(|cx| TableState::new(Results::new(width, owner), window, cx).row_selectable(true));
        let resize = cx.observe_window_bounds(window, |this, window, cx| {
            let widths = result_widths(window.viewport_size().width);
            this.table.update(cx, |table, cx| {
                if table.delegate().widths != widths {
                    table.delegate_mut().widths = widths;
                    table.refresh(cx);
                }
            });
        });
        let app_icon = cx.svg_renderer().render_single_frame(APP_ICON, 1.).ok();
        let input_sub = cx.subscribe_in(
            &input,
            window,
            |this, state, event, window, cx| match event {
                InputEvent::Change if !state.read(cx).is_composing() => {
                    this.change_query(state.read(cx).value().trim().to_owned(), cx);
                }
                InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                    if this.pending || this.busy || this.debounce.is_some() {
                        this.debounce = None;
                        this.maybe_search(None, cx);
                    } else if !this.table.read(cx).delegate().rows.is_empty() {
                        this.table.update(cx, |table, cx| {
                            table.set_selected_row(0, cx);
                            table.focus_handle(cx).focus(window, cx);
                        });
                    } else {
                        this.refresh(cx);
                    }
                }
                _ => {}
            },
        );
        let table_sub = cx.subscribe_in(&table, window, |_, table, event, window, cx| {
            if let TableEvent::SelectRow(i) = *event {
                table.update(cx, |table, cx| {
                    table.delegate_mut().selected = Some(i);
                    cx.notify();
                });
            }
            if let TableEvent::DoubleClickedRow(i) = *event {
                let path = table
                    .read(cx)
                    .delegate()
                    .rows
                    .get(i)
                    .map(|r| r.path.clone());
                if let Some(path) = path {
                    open_item(&path, window, cx);
                }
            }
        });
        input.read(cx).focus_handle(cx).focus(window, cx);
        let retry_engine = Arc::new(AtomicBool::new(false));
        if let Some(client) = client.clone() {
            let retry = retry_engine.clone();
            let executor = cx.background_executor().clone();
            cx.spawn(async move |view, app| {
                let mut engine = Engine::new(client);
                loop {
                    let again = retry.swap(false, Ordering::Relaxed);
                    let (worker, response) = executor
                        .spawn(async move {
                            let response = engine.tick(again);
                            (engine, response)
                        })
                        .await;
                    engine = worker;
                    if view
                        .update(app, |this, cx| this.receive_status(response, cx))
                        .is_err()
                    {
                        break;
                    }
                    executor.timer(STATUS_INTERVAL).await;
                }
            })
            .detach();
        }
        Self {
            client,
            input,
            table,
            status: None,
            connection_error,
            starting: false,
            rescanning: false,
            retry_engine,
            search_error: None,
            query: String::new(),
            kind: Kind::All,
            app_icon,
            total: None,
            cursor: None,
            result_fresh: None,
            revision: 0,
            pending: false,
            busy: false,
            debounce: None,
            _subscriptions: vec![input_sub, table_sub, resize],
        }
    }


}

pub(crate) struct EmptyState {
    title: &'static str,
    detail: String,
    retry: bool,
}
impl EmptyState {
    /// 构造空状态提示。
    pub(crate) fn new(title: &'static str, detail: impl Into<String>, retry: bool) -> Self {
        Self {
            title,
            detail: detail.into(),
            retry,
        }
    }
}
