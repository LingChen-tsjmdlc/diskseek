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
    /// 更新关键词并触发搜索。
    pub(crate) fn change_query(&mut self, query: String, cx: &mut Context<Self>) {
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

    /// 清空结果并重置选中与滚动。
    pub(crate) fn release_results(&mut self, cx: &mut Context<Self>) {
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

    /// 以当前条件重新发起一次搜索。
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.revision += 1;
        self.cursor = None;
        self.search_error = None;
        self.pending = true;
        self.debounce = None;
        self.maybe_search(None, cx);
    }

    /// 接收状态轮询结果并决定是否刷新。
    pub(crate) fn receive_status(&mut self, response: Connection, cx: &mut Context<Self>) {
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

    /// 在无在途请求时发起搜索或分页。
    pub(crate) fn maybe_search(&mut self, cursor: Option<String>, cx: &mut Context<Self>) {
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

    /// 处理一次搜索响应并更新表格。
    pub(crate) fn search_finished(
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

    /// 返回当前选中行路径。
    pub(crate) fn selected_path(&self, cx: &App) -> Option<String> {
        let table = self.table.read(cx);
        table
            .selected_row()
            .and_then(|i| table.delegate().rows.get(i))
            .map(|item| item.path.clone())
    }

    /// 清空关键词并恢复浏览。
    pub(crate) fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus_handle(cx).focus(window, cx);
        });
        self.change_query(String::new(), cx);
    }

    /// 切换文件类型筛选。
    pub(crate) fn set_kind(&mut self, kind: Kind, cx: &mut Context<Self>) {
        if self.kind != kind {
            self.kind = kind;
            self.release_results(cx);
            self.refresh(cx);
        }
    }

}
