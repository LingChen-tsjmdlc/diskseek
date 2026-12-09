#![allow(unused_imports)]
use super::*;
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

impl SearchWindow {
    /// 渲染搜索输入栏与筛选按钮。
    pub(crate) fn search_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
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
    /// 设置视觉评审用的固定数据。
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

    /// 给出底栏状态文案。
    pub(crate) fn status_line(&self) -> String {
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

    /// 给出当前空状态提示。
    pub(crate) fn empty_state(&self) -> EmptyState {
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

    /// 按连接状态重试连接或重新扫描。
    pub(crate) fn retry(&mut self, cx: &mut Context<Self>) {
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

