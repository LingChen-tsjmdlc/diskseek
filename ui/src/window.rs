use crate::{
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

const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
const DEBOUNCE: Duration = Duration::from_millis(150);
const STATUS_INTERVAL: Duration = Duration::from_millis(400);
const CACHED_RESULT_ROWS: usize = 6_000;
const GUTTER: f32 = 16.;
const TITLE_HEIGHT: f32 = 40.;
const SEARCH_HEIGHT: f32 = 38.;
const HEADER_HEIGHT: f32 = 32.;
const ROW_HEIGHT: f32 = 37.;
const FOOTER_HEIGHT: f32 = 34.;
const APP_ICON: &[u8] = include_bytes!("../diskseek-icon.svg");
const FILTER_ICON: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="M3.6 5.2h12.8M5.8 10h8.4m-5.9 4.8h3.4" fill="none" stroke="black" stroke-width="1.55" stroke-linecap="round"/></svg>"#;

fn result_widths(viewport: Pixels) -> [Pixels; 4] {
    let available = (viewport.as_f32() - 2. * GUTTER - 2.).max(380.);
    let fractions = [1.1, 1.72, 0.40, 0.79];
    let mut widths = fractions.map(|weight| available * weight / 4.01);
    if widths[2] < 63. {
        let remainder = available - 63.;
        for i in [0, 1, 3] {
            widths[i] = remainder * fractions[i] / 3.61;
        }
        widths[2] = 63.;
    }
    widths.map(px)
}

actions!(
    diskseek_ui,
    [
        FocusSearch,
        OpenResult,
        RevealResult,
        CopyPath,
        RetrySearch,
        ClearSearch,
        ClearFilter,
        QuitWindow
    ]
);

struct Results {
    rows: Vec<Row>,
    widths: [Pixels; 4],
    owner: WeakEntity<SearchWindow>,
    can_page: bool,
    selected: Option<usize>,
}

impl Results {
    fn new(width: Pixels, owner: WeakEntity<SearchWindow>) -> Self {
        Self {
            rows: Vec::new(),
            widths: result_widths(width),
            owner,
            can_page: false,
            selected: None,
        }
    }

    fn column_def(&self, i: usize) -> Column {
        let (key, label) = [
            ("name", "名称"),
            ("path", "所在文件夹"),
            ("size", "大小"),
            ("modified", "修改时间"),
        ][i];
        let col = Column::new(key, label)
            .width(self.widths[i])
            .paddings(Edges {
                top: px(0.),
                bottom: px(0.),
                left: px(12.),
                right: px(12.),
            });
        if i == 2 { col.text_right() } else { col }
    }

    fn cell(&self, row: usize, col: usize) -> Option<SharedString> {
        let item = self.rows.get(row)?;
        Some(
            match col {
                0 => item.name.clone(),
                1 => item.dir.replace('/', "\\"),
                2 => item.size.map_or_else(|| "—".into(), format_size),
                3 => chrono::DateTime::from_timestamp(item.modified, 0).map_or_else(
                    || "—".into(),
                    |t| {
                        t.with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                    },
                ),
                _ => return None,
            }
            .into(),
        )
    }
}

impl TableDelegate for Results {
    fn columns_count(&self, _: &App) -> usize {
        self.widths.len()
    }
    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }
    fn column(&self, i: usize, _: &App) -> Column {
        self.column_def(i)
    }

    fn render_th(
        &mut self,
        i: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .when(i == 2, |cell| cell.text_right())
            .child(self.column_def(i).name)
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let label = self.cell(row, col).unwrap_or_default();
        let selected = col == 0 && self.selected == Some(row);
        let theme = cx.theme();
        let color = if col == 0 {
            theme.foreground
        } else {
            theme.muted_foreground
        };
        div()
            .relative()
            .flex()
            .h_full()
            .items_center()
            .gap_2()
            .w_full()
            .min_w_0()
            .text_size(px(if col == 0 { 13. } else { 12. }))
            .when(selected, |cell| {
                cell.child(
                    div()
                        .absolute()
                        .left(px(-12.))
                        .top_0()
                        .bottom_0()
                        .w(px(2.))
                        .bg(theme.primary),
                )
            })
            .when(col == 2, |cell| cell.justify_end())
            .text_color(color)
            .when(col == 0, |cell| {
                let folder = self.rows.get(row).is_some_and(|r| r.size.is_none());
                cell.child(
                    Icon::new(if folder {
                        IconName::Folder
                    } else {
                        IconName::File
                    })
                    .size(px(14.))
                    .text_color(if folder {
                        theme.primary
                    } else {
                        theme.muted_foreground
                    }),
                )
            })
            .child(div().min_w_0().truncate().child(label))
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        self.cell(row, col)
    }

    fn has_more(&self, _: &App) -> bool {
        self.can_page
    }

    fn load_more_threshold(&self) -> usize {
        24
    }

    fn load_more(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        let owner = self.owner.clone();
        cx.defer(move |cx| {
            let _ = owner.update(cx, |view, cx| {
                if let Some(cursor) = view.cursor.clone() {
                    view.maybe_search(Some(cursor), cx);
                }
            });
        });
    }

    fn context_menu(
        &mut self,
        row: usize,
        menu: PopupMenu,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let Some(item) = self.rows.get(row) else {
            return menu;
        };
        let open = item.path.clone();
        let reveal = item.path.clone();
        let copy = item.path.clone();
        menu.item(
            PopupMenuItem::new("打开").on_click(move |_, window, cx| open_item(&open, window, cx)),
        )
        .item(
            PopupMenuItem::new("打开所在位置")
                .on_click(move |_, _, cx| cx.reveal_path(Path::new(&reveal))),
        )
        .item(PopupMenuItem::new("复制完整路径").on_click(move |_, _, cx| copy_path(&copy, cx)))
    }
}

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

    fn change_query(&mut self, query: String, cx: &mut Context<Self>) {
        if query == self.query {
            return;
        }
        self.query = query;
        self.release_results(cx);
        self.pending = true;
        self.debounce = None;
        if self.query.is_empty() {
            self.maybe_search(None, cx);
        } else {
            let executor = cx.background_executor().clone();
            let revision = self.revision;
            self.debounce = Some(cx.spawn(async move |view, app| {
                executor.timer(DEBOUNCE).await;
                let _ = view.update(app, |this, cx| {
                    if revision == this.revision {
                        if let Some(task) = this.debounce.take() {
                            task.detach();
                        }
                        this.maybe_search(None, cx);
                    }
                });
            }));
        }
        cx.notify();
    }

    fn release_results(&mut self, cx: &mut Context<Self>) {
        self.revision += 1;
        self.total = None;
        self.cursor = None;
        self.result_fresh = None;
        self.search_error = None;
        self.table.update(cx, |table, cx| {
            table.delegate_mut().rows.clear();
            table.delegate_mut().can_page = false;
            table.delegate_mut().selected = None;
            table.clear_selection(cx);
            cx.notify();
        });
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.revision += 1;
        self.cursor = None;
        self.search_error = None;
        self.pending = true;
        self.debounce = None;
        self.maybe_search(None, cx);
    }

    fn receive_status(&mut self, response: Connection, cx: &mut Context<Self>) {
        let previous = self.status.clone();
        let previous_error = self.connection_error.clone();
        let was_starting = self.starting;
        match response {
            Connection::Ready(status) => {
                self.starting = false;
                self.connection_error = None;
                let can_search = status.state != "building" && status.state != "failed";
                let lost_filter = !status.browse_and_kind_filter && self.kind != Kind::All;
                if lost_filter {
                    self.kind = Kind::All;
                    self.release_results(cx);
                }
                let refresh = can_search
                    && (lost_filter
                        || previous_error.is_some()
                        || previous.as_ref().is_none_or(|prev| {
                            prev.state == "building" || prev.state == "failed"
                        }));
                self.status = Some(status);
                if refresh && self.debounce.is_none() {
                    self.refresh(cx);
                }
            }
            Connection::Connecting => {}
            Connection::Starting => {
                self.starting = true;
                self.status = None;
                self.connection_error = None;
            }
            Connection::Failed(error) => {
                self.starting = false;
                self.status = None;
                self.connection_error = Some(if error.code == "SERVICE_NOT_RUNNING" {
                    "指定的索引服务未运行，请确认通道后重试。".into()
                } else {
                    error.message
                });
            }
        }
        if previous != self.status
            || previous_error != self.connection_error
            || was_starting != self.starting
        {
            cx.notify();
        }
    }

    fn maybe_search(&mut self, cursor: Option<String>, cx: &mut Context<Self>) {
        if self.busy || (cursor.is_none() && !self.pending) {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        if self
            .status
            .as_ref()
            .is_none_or(|s| s.state == "building" || s.state == "failed")
        {
            return;
        }
        self.pending = false;
        self.busy = true;
        let revision = self.revision;
        let query = self.query.clone();
        let kind = self.kind;
        let more = cursor.is_some();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |view, app| {
            let response = executor
                .spawn(async move { client.search(query, cursor, kind) })
                .await;
            let _ = view.update(app, |this, cx| {
                this.search_finished(revision, more, response, cx)
            });
        })
        .detach();
        cx.notify();
    }

    fn search_finished(
        &mut self,
        revision: u64,
        more: bool,
        response: Result<Page, Failure>,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        if revision == self.revision {
            match response {
                Ok(page) => {
                    if more && self.result_fresh != Some(page.fresh) {
                        self.refresh(cx);
                        cx.notify();
                        return;
                    }
                    self.total = Some(page.total);
                    self.cursor = page.cursor;
                    self.result_fresh = Some(page.fresh);
                    self.search_error = None;
                    let can_page = self.cursor.is_some();
                    let bounded_preview = self
                        .client
                        .as_ref()
                        .is_some_and(|c| c.socket.starts_with("diskseek-preview-"));
                    self.table.update(cx, |table, cx| {
                        table.delegate_mut().can_page = can_page;
                        if more {
                            let rows = &mut table.delegate_mut().rows;
                            rows.extend(page.rows);
                            let remove = if bounded_preview {
                                rows.len().saturating_sub(CACHED_RESULT_ROWS)
                            } else {
                                0
                            };
                            if remove != 0 {
                                rows.drain(..remove);
                                let handle =
                                    table.vertical_scroll_handle.0.borrow().base_handle.clone();
                                let mut offset = handle.offset();
                                offset.y = (offset.y + px(ROW_HEIGHT * remove as f32)).min(px(0.));
                                handle.set_offset(offset);
                                table.clear_selection(cx);
                                table.delegate_mut().selected = None;
                            }
                        } else {
                            table.delegate_mut().rows = page.rows;
                            table.clear_selection(cx);
                            table.delegate_mut().selected = None;
                            if !table.delegate().rows.is_empty() {
                                table.delegate_mut().selected = Some(0);
                                table.set_selected_row(0, cx);
                                table.scroll_to_row(0, cx);
                            }
                        }
                        cx.notify();
                    });
                    if !page.fresh && self.status.as_ref().is_some_and(|s| s.fresh) {
                        if let Some(status) = self.status.as_mut() {
                            status.fresh = false;
                        }
                    }
                }
                Err(error) => {
                    self.search_error = Some(error.message);
                    if more {
                        self.table.update(cx, |table, cx| {
                            table.delegate_mut().can_page = false;
                            cx.notify();
                        });
                    }
                }
            }
        }
        if self.pending && self.debounce.is_none() {
            self.maybe_search(None, cx);
        }
        cx.notify();
    }

    fn selected_path(&self, cx: &App) -> Option<String> {
        let table = self.table.read(cx);
        table
            .selected_row()
            .and_then(|i| table.delegate().rows.get(i))
            .map(|item| item.path.clone())
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus_handle(cx).focus(window, cx);
        });
        self.change_query(String::new(), cx);
    }

    fn set_kind(&mut self, kind: Kind, cx: &mut Context<Self>) {
        if self.kind != kind {
            self.kind = kind;
            self.release_results(cx);
            self.refresh(cx);
        }
    }

    fn menu(&self, cx: &App) -> impl IntoElement {
        let file_focus = self.table.read(cx).focus_handle(cx);
        let edit_focus = self.input.read(cx).focus_handle(cx);
        let view_focus = edit_focus.clone();
        div()
            .flex()
            .items_center()
            .gap(px(2.))
            .h_full()
            .flex_shrink_0()
            .child(
                Button::new("file")
                    .ghost()
                    .small()
                    .label("文件")
                    .dropdown_menu(move |menu, _, _| {
                        menu.action_context(file_focus.clone())
                            .menu("打开选中项", Box::new(OpenResult))
                            .menu("打开所在位置", Box::new(RevealResult))
                            .separator()
                            .menu("关闭窗口", Box::new(QuitWindow))
                    }),
            )
            .child(
                Button::new("edit")
                    .ghost()
                    .small()
                    .label("编辑")
                    .dropdown_menu(move |menu, _, _| {
                        menu.action_context(edit_focus.clone())
                            .menu("定位搜索框", Box::new(FocusSearch))
                            .menu("清空搜索", Box::new(ClearSearch))
                            .menu("复制完整路径", Box::new(CopyPath))
                    }),
            )
            .child(
                Button::new("view")
                    .ghost()
                    .small()
                    .label("查看")
                    .dropdown_menu(move |menu, _, _| {
                        menu.action_context(view_focus.clone())
                            .menu("清除筛选", Box::new(ClearFilter))
                            .menu("刷新结果", Box::new(RetrySearch))
                            .separator()
                            .label("跟随系统主题")
                    }),
            )
            .child(
                Button::new("help")
                    .ghost()
                    .small()
                    .label("帮助")
                    .dropdown_menu(|menu, _, _| {
                        menu.item(
                            PopupMenuItem::new("关于 diskseek").on_click(|_, window, cx| {
                                window.open_dialog(cx, |dialog, _, _| {
                                    dialog
                                        .title("关于 diskseek")
                                        .child(format!("diskseek {VERSION} · 本地文件搜索"))
                                });
                            }),
                        )
                    }),
            )
    }

    fn titlebar(&self, window: &Window, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let max_icon = if window.is_maximized() {
            IconName::WindowRestore
        } else {
            IconName::WindowMaximize
        };
        let buttons = [
            (
                "window-min",
                WindowControlArea::Min,
                IconName::WindowMinimize,
            ),
            ("window-max", WindowControlArea::Max, max_icon),
            (
                "window-close",
                WindowControlArea::Close,
                IconName::WindowClose,
            ),
        ];
        div()
            .id("titlebar")
            .flex()
            .items_center()
            .h(px(TITLE_HEIGHT))
            .flex_shrink_0()
            .pl(px(12.))
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .when_some(self.app_icon.clone(), |bar, icon| {
                        bar.child(img(icon).size(px(22.)))
                    })
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("diskseek"),
                    ),
            )
            .child(
                div()
                    .ml(px(10.))
                    .mr(px(10.))
                    .h(px(16.))
                    .w(px(1.))
                    .bg(border),
            )
            .child(self.menu(cx))
            .child(
                div()
                    .id("titlebar-drag")
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            )
            .children(buttons.into_iter().map(|(id, area, icon)| {
                let hover = if area == WindowControlArea::Close {
                    theme.danger
                } else {
                    theme.foreground
                };
                let hover_bg = theme.table_hover;
                div()
                    .id(id)
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(42.))
                    .h_full()
                    .flex_shrink_0()
                    .window_control_area(area)
                    .text_color(muted)
                    .hover(move |s| s.bg(hover_bg).text_color(hover))
                    .child(Icon::new(icon).size(px(14.)))
            }))
    }

    fn search_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, border, accent) = (theme.muted_foreground, theme.border, theme.primary);
        let dark = theme.is_dark();
        let focused =
            self.input.read(cx).focus_handle(cx).is_focused(window) && window.is_window_active();
        let can_filter = self
            .status
            .as_ref()
            .is_some_and(|s| s.browse_and_kind_filter);
        let kind = self.kind;
        let view = cx.entity().downgrade();
        let filter = Button::new("query-filter")
            .ghost()
            .w(px(30.))
            .h(px(28.))
            .accessibility_label("筛选对象类型")
            .disabled(!can_filter)
            .when(kind != Kind::All, |b| {
                b.bg(appearance::accent_wash(dark)).text_color(accent)
            })
            .child(
                svg()
                    .data(FILTER_ICON)
                    .size(px(16.))
                    .text_color(if kind == Kind::All { muted } else { accent }),
            )
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let mut menu = menu.label("对象类型");
                for (value, title) in [
                    (Kind::All, "全部对象"),
                    (Kind::Files, "仅文件"),
                    (Kind::Folders, "仅文件夹"),
                ] {
                    let view = view.clone();
                    menu = menu.item(PopupMenuItem::new(title).checked(value == kind).on_click(
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.set_kind(value, cx));
                        },
                    ));
                }
                menu
            });
        div()
            .id("search-frame")
            .flex()
            .items_center()
            .w_full()
            .h(px(SEARCH_HEIGHT))
            .flex_shrink_0()
            .pl(px(11.))
            .pr(px(5.))
            .gap(px(9.))
            .rounded(px(7.))
            .border_1()
            .border_color(if focused { accent } else { border })
            .bg(appearance::search_fill(dark))
            .child(
                div()
                    .id("query-magnifier")
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.input.read(cx).focus_handle(cx).focus(window, cx);
                    }))
                    .child(Icon::new(IconName::Search).size(px(16.)).text_color(muted)),
            )
            .child(
                div().flex_1().min_w_0().h_full().child(
                    Input::new(&self.input)
                        .appearance(false)
                        .bordered(false)
                        .focus_bordered(false)
                        .w_full()
                        .h_full()
                        .px_0()
                        .py_0()
                        .text_size(px(14.))
                        .line_height(px(20.)),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(muted)
                            .line_height(px(17.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(border)
                            .px(px(5.))
                            .py(px(1.))
                            .child("Ctrl+F"),
                    )
                    .when(!self.input.read(cx).value().is_empty(), |bar| {
                        bar.child(
                            Button::new("query-clear")
                                .ghost()
                                .w(px(30.))
                                .h(px(28.))
                                .accessibility_label("清空搜索")
                                .icon(IconName::WindowClose)
                                .text_color(muted)
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.clear_search(window, cx)
                                    }),
                                ),
                        )
                    })
                    .child(div().w(px(1.)).h(px(16.)).bg(border))
                    .child(filter),
            )
    }

    #[cfg(debug_assertions)]
    pub(crate) fn set_visual_fixture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connection_error = None;
        self.query = "设计".into();
        self.input
            .update(cx, |input, cx| input.set_value("设计", window, cx));
        let fixtures = [
            (
                "方案设计稿.fig",
                "D:/Workspace/品牌更新",
                Some(13_002_342),
                "2026-12-08 10:22",
            ),
            (
                "界面设计",
                "D:/Workspace/diskseek",
                None,
                "2026-12-08 09:18",
            ),
            (
                "角色设计稿.psd",
                "E:/资产库/角色/主要角色",
                Some(90_387_251),
                "2026-12-07 16:41",
            ),
            (
                "交互设计说明.md",
                "D:/Workspace/diskseek/文档",
                Some(8_909),
                "2026-12-07 15:06",
            ),
            (
                "关卡设计.blend",
                "E:/资产库/关卡/测试场景",
                Some(44_879_053),
                "2026-12-06 18:35",
            ),
            ("设计参考", "E:/参考资料/产品", None, "2026-12-05 13:12"),
            (
                "设计评审.pdf",
                "D:/Workspace/品牌更新/评审",
                Some(2_202_010),
                "2026-12-04 14:07",
            ),
        ];
        use chrono::TimeZone as _;
        let rows = fixtures
            .into_iter()
            .map(|(name, dir, size, time)| Row {
                path: format!("{dir}/{name}"),
                name: name.into(),
                dir: dir.into(),
                size,
                modified: chrono::Local
                    .from_local_datetime(
                        &chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M").unwrap(),
                    )
                    .single()
                    .unwrap()
                    .timestamp(),
            })
            .collect();
        self.status = Some(Status {
            state: "ready".into(),
            count: 7,
            fresh: true,
            progress: None,
            reason: None,
            generation: 0,
            browse_and_kind_filter: true,
        });
        self.total = Some(7);
        self.result_fresh = Some(true);
        self.table.update(cx, |table, cx| {
            table.delegate_mut().rows = rows;
            table.delegate_mut().selected = Some(0);
            table.set_selected_row(0, cx);
            cx.notify();
        });
        window.blur(cx);
        cx.notify();
    }

    fn status_line(&self) -> String {
        if self.connection_error.is_some() {
            return "索引不可用".into();
        }
        let Some(status) = &self.status else {
            return if self.starting {
                "正在启动索引"
            } else {
                "正在连接"
            }
            .into();
        };
        match status.state.as_str() {
            "building" => status
                .progress
                .as_ref()
                .map_or_else(|| "正在建立索引".into(), |(stage, _)| stage.clone()),
            "catching_up" => "正在更新 · 使用旧索引（对象数暂不刷新）".into(),
            "failed" => "索引建立失败".into(),
            _ if self.result_fresh == Some(false) => "结果待更新".into(),
            _ if status.state == "degraded" => status
                .reason
                .clone()
                .unwrap_or_else(|| "索引部分不可用".into()),
            _ if self.busy || self.pending => "正在搜索".into(),
            _ if status.progress.is_some() => status.progress.as_ref().unwrap().0.clone(),
            _ if status.fresh => "索引已追平".into(),
            _ => "索引尚未追平".into(),
        }
    }

    fn empty_state(&self) -> EmptyState {
        if let Some(error) = &self.connection_error {
            return EmptyState::new("索引暂时不可用", error, self.client.is_some());
        }
        let Some(status) = &self.status else {
            return EmptyState::new(
                "正在准备索引",
                "你可以先输入关键词。索引可用后会自动搜索。",
                false,
            );
        };
        match status.state.as_str() {
            "building" => {
                return EmptyState::new(
                    "正在建立文件索引",
                    "首次使用需要扫描磁盘。可以先输入关键词，建好后会自动显示结果。",
                    false,
                );
            }
            "failed" if self.rescanning => {
                return EmptyState::new(
                    "正在重试建立索引",
                    "可以先输入关键词，索引就绪后会自动搜索。",
                    false,
                );
            }
            "failed" => {
                return EmptyState::new(
                    "无法建立索引",
                    self.search_error
                        .as_deref()
                        .or(status.reason.as_deref())
                        .unwrap_or("请检查索引范围和磁盘访问权限。"),
                    true,
                );
            }
            _ => {}
        }
        if let Some(error) = &self.search_error {
            return EmptyState::new("搜索暂未完成", error, true);
        }
        if self.busy || self.pending || self.debounce.is_some() {
            let title = if self.query.is_empty() {
                "正在读取文件列表"
            } else {
                "正在查找"
            };
            return EmptyState::new(title, "结果会显示在这里。", false);
        }
        if self.query.is_empty() {
            return EmptyState::new(
                "索引中没有对象",
                "索引范围内没有可显示的文件或文件夹。",
                false,
            );
        }
        if self.result_fresh == Some(false) {
            return EmptyState::new(
                "旧索引中没有匹配项",
                "正在补齐变化，完成后会自动重新搜索。",
                false,
            );
        }
        EmptyState::new(
            "没有匹配的对象",
            "试试更短的关键词，或确认文件名的拼写。",
            false,
        )
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        if self.status.as_ref().is_some_and(|s| s.state == "failed") {
            if self.rescanning {
                return;
            }
            let Some(client) = self.client.clone() else {
                return;
            };
            self.rescanning = true;
            let executor = cx.background_executor().clone();
            cx.spawn(async move |view, app| {
                let result = executor.spawn(async move { client.rescan() }).await;
                let _ = view.update(app, |this, cx| {
                    this.rescanning = false;
                    this.search_error = result.err().map(|e| e.message);
                    cx.notify();
                });
            })
            .detach();
        } else {
            self.retry_engine.store(true, Ordering::Relaxed);
            self.refresh(cx);
        }
        cx.notify();
    }
}

struct EmptyState {
    title: &'static str,
    detail: String,
    retry: bool,
}

impl EmptyState {
    fn new(title: &'static str, detail: impl Into<String>, retry: bool) -> Self {
        Self {
            title,
            detail: detail.into(),
            retry,
        }
    }
}

impl Render for SearchWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let background = theme.background;
        let foreground = theme.foreground;
        let muted = theme.muted_foreground;
        let border = theme.border;
        let accent = theme.primary;
        let workspace = theme.popover;
        let has_rows = !self.table.read(cx).delegate().rows.is_empty();
        let state_color = if self.connection_error.is_some()
            || self.status.as_ref().is_some_and(|s| s.state == "failed")
        {
            theme.danger
        } else if self
            .status
            .as_ref()
            .is_some_and(|s| s.state == "degraded" || s.state == "catching_up")
        {
            theme.warning
        } else if self.status.as_ref().is_some_and(|s| s.fresh) {
            accent
        } else {
            theme.warning
        };
        let count = self.status.as_ref().map(|s| s.count);
        let count = count.map_or_else(|| "—".into(), group_digits);
        let progress = self
            .status
            .as_ref()
            .and_then(|s| s.progress.as_ref())
            .map(|(_, percent)| *percent);
        let status = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(GUTTER))
            .h(px(FOOTER_HEIGHT))
            .flex_shrink_0()
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .child(div().text_color(muted).child("对象数"))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(count)),
            )
            .child(div().flex_1().min_w_0())
            .child(
                div()
                    .size(px(6.))
                    .rounded_full()
                    .flex_shrink_0()
                    .bg(state_color),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(muted)
                    .child(self.status_line()),
            )
            .when_some(progress, |bar, value| {
                bar.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .child(
                            Progress::new("catch-up-progress")
                                .accessibility_label("追平进度")
                                .w(px(74.))
                                .color(accent)
                                .value(value as f32),
                        )
                        .child(
                            div()
                                .w(px(58.))
                                .text_right()
                                .text_color(muted)
                                .child(format!("{value:.2}%")),
                        ),
                )
            })
            .child(
                div()
                    .pl(px(9.))
                    .flex_shrink_0()
                    .border_l_1()
                    .border_color(border)
                    .text_color(muted)
                    .child(VERSION),
            );
        let empty = (!has_rows).then(|| self.empty_state());
        div()
            .size_full()
            .flex()
            .flex_col()
            .font_family("Segoe UI Variable")
            .text_size(px(13.))
            .bg(background)
            .text_color(foreground)
            .key_context("Diskseek")
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.input.read(cx).focus_handle(cx).focus(window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenResult, window, cx| {
                if let Some(path) = this.selected_path(cx) {
                    open_item(&path, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RevealResult, _, cx| {
                if let Some(path) = this.selected_path(cx) {
                    cx.reveal_path(Path::new(&path));
                }
            }))
            .on_action(cx.listener(|this, _: &CopyPath, _, cx| {
                if let Some(path) = this.selected_path(cx) {
                    copy_path(&path, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RetrySearch, _, cx| this.refresh(cx)))
            .on_action(
                cx.listener(|this, _: &ClearSearch, window, cx| this.clear_search(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ClearFilter, _, cx| this.set_kind(Kind::All, cx)))
            .on_action(cx.listener(|_, _: &QuitWindow, window, _| window.remove_window()))
            .child(self.titlebar(window, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .px(px(GUTTER))
                    .pt(px(12.))
                    .gap(px(10.))
                    .child(self.search_bar(window, cx))
                    .child(
                        div()
                            .id("results-frame")
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .border_1()
                            .border_color(border)
                            .rounded_tl(px(6.))
                            .rounded_tr(px(6.))
                            .bg(workspace)
                            .when(has_rows, |area| {
                                area.child(
                                    DataTable::new(&self.table)
                                        .with_size(px(ROW_HEIGHT))
                                        .header_row_height(px(HEADER_HEIGHT))
                                        .bordered(false)
                                        .scrollbar_visible(true, false)
                                        .stripe(false),
                                )
                            })
                            .when_some(empty, |area, state| {
                                area.child(
                                    div()
                                        .size_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .px_6()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .max_w(px(350.))
                                                .w_full()
                                                .items_center()
                                                .gap(px(9.))
                                                .text_center()
                                                .child(
                                                    Icon::new(
                                                        if self.status.as_ref().is_some_and(|s| {
                                                            s.state == "ready"
                                                                || s.state == "catching_up"
                                                        }) {
                                                            IconName::Search
                                                        } else {
                                                            IconName::Inbox
                                                        },
                                                    )
                                                    .size(px(22.))
                                                    .text_color(accent),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(16.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .child(state.title),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(13.))
                                                        .line_height(px(22.))
                                                        .text_color(muted)
                                                        .child(state.detail),
                                                )
                                                .when(state.retry, |content| {
                                                    content.child(
                                                        Button::new("retry-index")
                                                            .small()
                                                            .label("重试")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| this.retry(cx),
                                                            )),
                                                    )
                                                }),
                                        ),
                                )
                            }),
                    ),
            )
            .child(status)
    }
}

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl+f", FocusSearch, Some("Diskseek")),
        KeyBinding::new("enter", OpenResult, Some("Diskseek && DataTable")),
        KeyBinding::new("f5", RetrySearch, Some("Diskseek")),
    ]);
}

fn copy_path(path: &str, cx: &App) {
    cx.write_to_clipboard(ClipboardItem::new_string(path.replace('/', "\\")));
}

fn open_item(path: &str, window: &mut Window, cx: &mut App) {
    if let Err(error) = open_path(path) {
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title("无法打开").child(error.clone())
        });
    }
}

#[cfg(windows)]
fn open_path(path: &str) -> Result<(), String> {
    use std::ffi::c_void;
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }
    let path = path.replace('/', "\\");
    if !Path::new(&path).is_absolute() || path.contains('\0') {
        return Err("结果不是有效的绝对路径。".into());
    }
    let encode = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<_>>();
    let (operation, file) = (encode("open"), encode(&path));
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    };
    if result <= 32 {
        Err(format!(
            "Windows 无法打开此项（错误 {result}）。文件可能已移动，或没有关联的程序。"
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn open_path(_: &str) -> Result<(), String> {
    Err("此版本仅在 Windows 上支持打开文件。".into())
}

fn format_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if value < 1024. || unit == "TB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.;
    }
    unreachable!()
}

fn group_digits(value: u64) -> String {
    let value = value.to_string();
    let mut result = String::new();
    for (i, c) in value.chars().enumerate() {
        if i != 0 && (value.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(c);
    }
    result
}
