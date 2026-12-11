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

pub(crate) struct Results {
    pub(crate) rows: Vec<Row>,
    pub(crate) widths: [Pixels; 4],
    pub(crate) owner: WeakEntity<SearchWindow>,
    pub(crate) can_page: bool,
    pub(crate) selected: Option<usize>,
}

impl Results {
    /// 构造结果表委托。
    pub(crate) fn new(width: Pixels, owner: WeakEntity<SearchWindow>) -> Self {
        Self {
            rows: Vec::new(),
            widths: result_widths(width),
            owner,
            can_page: false,
            selected: None,
        }
    }

    /// 给出指定列的定义。
    pub(crate) fn column_def(&self, i: usize) -> Column {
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

    /// 读取指定行列文本。
    pub(crate) fn cell(&self, row: usize, col: usize) -> Option<SharedString> {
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
    /// 返回列数。
    fn columns_count(&self, _: &App) -> usize {
        self.widths.len()
    }
    /// 返回行数。
    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }
    /// 返回指定列定义。
    fn column(&self, i: usize, _: &App) -> Column {
        self.column_def(i)
    }

    /// 渲染表头单元格。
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

    /// 渲染数据单元格。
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

    /// 渲染空结果提示。
    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
    }

    /// 返回单元格无障碍标签。
    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        self.cell(row, col)
    }

    /// 判断是否还能加载更多。
    fn has_more(&self, _: &App) -> bool {
        self.can_page
    }

    /// 给出触发加载更多的剩余行数。
    fn load_more_threshold(&self) -> usize {
        24
    }

    /// 触达底部时请求下一页。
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

    /// 渲染行右键菜单。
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

