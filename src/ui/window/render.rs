#![allow(unused_imports)]
use super::*;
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

impl SearchWindow {
    /// 渲染顶部菜单。
    pub(crate) fn menu(&self, cx: &App) -> impl IntoElement {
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

    /// 渲染标题栏。
    pub(crate) fn titlebar(&self, window: &Window, cx: &App) -> impl IntoElement {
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

}

impl Render for SearchWindow {
    /// 渲染整个窗口布局。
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
            .and_then(|s| s.progress.as_ref());
        let working = progress.is_some() || self.busy || self.rescanning
            || (self.client.is_some() && self.connection_error.is_none() && self.status.is_none())
            || self.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "building" | "catching_up"));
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
            .when(working, |bar| {
                let percent = progress.and_then(|progress| progress.percent);
                let count_text = progress.filter(|progress| progress.processed > 0)
                    .map(|progress| format!("{} 项", group_digits(progress.processed)));
                bar.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .map(|indicators| if let Some(value) = percent {
                            indicators.child(
                                Progress::new("catch-up-progress")
                                    .accessibility_label("追平进度")
                                    .w(px(74.)).color(accent).value(value as f32),
                            ).child(div().w(px(58.)).text_right().text_color(muted).child(format!("{value:.2}%")))
                        } else {
                            indicators.child(
                                div().w(px(74.)).h(px(5.)).relative().overflow_hidden().rounded_full().bg(theme.border)
                                    .child(div().absolute().top_0().h_full().w(px(24.)).rounded_full().bg(accent)
                                        .with_animation("activity-progress", Animation::new(Duration::from_millis(1_100)).repeat(),
                                            |segment, phase| segment.left(px(-24. + phase * 98.)))),
                            )
                        })
                        .when_some(count_text, |indicators, count| indicators.child(div().text_color(muted).child(count))),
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

