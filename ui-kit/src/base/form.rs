//! 表单基元：标签行（单行/块级）与分段选择器。

use gpui::{prelude::*, AnyElement, App, Context, IntoElement, Window, div, px, rgb, rgba};

use crate::Theme;

/// 单行标签行：`标签 [child]`，垂直居中（label 固定 72px 宽）。
pub fn labeled_row(label: &str, child: impl IntoElement, theme: Theme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap_3()
        .child(div().w(px(72.)).flex_none().text_color(rgb(theme.muted)).child(label.to_string()))
        .child(child)
        .into_any_element()
}

/// 块级标签行：标签贴首行（多行输入框等高子元素用）。
pub fn labeled_block(label: &str, child: impl IntoElement, theme: Theme) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap_3()
        .child(
            div()
                .w(px(72.))
                .flex_none()
                .pt(px(7.))
                .text_color(rgb(theme.muted))
                .child(label.to_string()),
        )
        .child(div().flex_1().min_w_0().child(child))
        .into_any_element()
}

/// 分段选择器（如 密码/密钥 切换）：选中段强调底色，其余描边。
/// `options: &[(标签, 值)]`，值需 Copy + PartialEq。
pub fn segmented<T: 'static, V: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(&str, V)],
    selected: V,
    theme: Theme,
    cx: &Context<T>,
    on_select: impl Fn(&mut T, V, &mut Window, &mut Context<T>) + 'static,
) -> AnyElement {
    let mut row = div().flex().gap_2();
    let on_select = std::rc::Rc::new(on_select);
    for (i, (label, value)) in options.iter().enumerate() {
        let value = *value;
        let is_sel = value == selected;
        let mut seg = div()
            .id((id, i))
            .px_3()
            .h(px(26.))
            .flex()
            .items_center()
            .rounded_sm()
            .text_size(px(13.))
            .child(label.to_string())
            .on_click({
                let on_select = on_select.clone();
                cx.listener(move |this: &mut T, _ev: &gpui::ClickEvent, window, cx| {
                    on_select(this, value, window, cx);
                })
            });
        seg = if is_sel {
            seg.bg(rgb(theme.accent)).text_color(rgb(theme.accent_dark))
        } else {
            seg.border_1()
                .border_color(rgb(theme.border))
                .text_color(rgb(theme.muted))
                .hover(|s| s.border_color(rgb(theme.accent)))
        };
        row = row.child(seg);
    }
    row.into_any_element()
}

/// 分段选择器（App 上下文版）：面板关联函数等无 `Context<T>` 的渲染路径用，
/// 视觉与 [`segmented`] 完全一致；on_pick 自带闭包（通常 `entity.update`）。
pub fn segmented_app<V: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(&str, V)],
    selected: V,
    theme: Theme,
    on_pick: impl Fn(V, &mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    let mut row = div().flex().gap_2();
    for (i, (label, value)) in options.iter().enumerate() {
        let value = *value;
        let is_sel = value == selected;
        let on_pick = on_pick.clone();
        let mut seg = div()
            .id((id, i))
            .px_3()
            .h(px(26.))
            .flex()
            .items_center()
            .rounded_sm()
            .text_size(px(13.))
            .child(label.to_string())
            .on_click(move |_ev: &gpui::ClickEvent, window, cx| {
                on_pick(value, window, cx);
            });
        seg = if is_sel {
            seg.bg(rgb(theme.accent)).text_color(rgb(theme.accent_dark))
        } else {
            seg.border_1()
                .border_color(rgb(theme.border))
                .text_color(rgb(theme.muted))
                .hover(|s| s.border_color(rgb(theme.accent)))
        };
        row = row.child(seg);
    }
    row.into_any_element()
}

/// 标签页栏（下划线式）：选中项强调色文字 + 2px 下划线，未选中 muted 悬停
/// 提亮；整行底部 1px 分割线。与 [`segmented`]（胶囊分段，表单值二选一）
/// 区分：tabs 用于内容区域切换（如面板内页签）。
pub fn tabs<T: 'static, V: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(&str, V)],
    selected: V,
    theme: Theme,
    cx: &Context<T>,
    on_select: impl Fn(&mut T, V, &mut Window, &mut Context<T>) + 'static,
) -> AnyElement {
    let mut row = div().flex().items_end().gap_3().border_b_1().border_color(rgb(theme.border));
    let on_select = std::rc::Rc::new(on_select);
    for (i, (label, value)) in options.iter().enumerate() {
        let value = *value;
        let is_sel = value == selected;
        let on_select = on_select.clone();
        let mut tab = div()
            .id((id, i))
            .px_2()
            .pb(px(4.))
            .text_size(px(12.))
            .line_height(px(18.))
            .cursor_pointer()
            .child(label.to_string())
            .on_click(cx.listener(move |this: &mut T, _ev: &gpui::ClickEvent, window, cx| {
                on_select(this, value, window, cx);
            }));
        // 选中/未选中同构（都带 2px 底边框，透明色占位）→ 基线严格齐平。
        tab = if is_sel {
            tab.text_color(rgb(theme.accent)).border_color(rgb(theme.accent))
        } else {
            tab.text_color(rgb(theme.muted))
                .border_color(rgb(0x00000000))
                .hover(|s| s.text_color(rgb(theme.text)))
        }
        .border_b_2();
        row = row.child(tab);
    }
    row.into_any_element()
}

/// 标签页栏（App 上下文版）：面板关联函数等无 `Context<T>` 的渲染路径用，
/// 视觉与 [`tabs`] 完全一致。
pub fn tabs_app<V: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(&str, V)],
    selected: V,
    theme: Theme,
    on_pick: impl Fn(V, &mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    let mut row = div().flex().items_end().gap_3().border_b_1().border_color(rgb(theme.border));
    for (i, (label, value)) in options.iter().enumerate() {
        let value = *value;
        let is_sel = value == selected;
        let on_pick = on_pick.clone();
        let mut tab = div()
            .id((id, i))
            .px_2()
            .pb(px(4.))
            .text_size(px(12.))
            .line_height(px(18.))
            .cursor_pointer()
            .child(label.to_string())
            .on_click(move |_ev: &gpui::ClickEvent, window, cx| {
                on_pick(value, window, cx);
            });
        tab = if is_sel {
            tab.text_color(rgb(theme.accent)).border_color(rgb(theme.accent))
        } else {
            tab.text_color(rgb(theme.muted))
                .border_color(rgb(0x00000000))
                .hover(|s| s.text_color(rgb(theme.text)))
        }
        .border_b_2();
        row = row.child(tab);
    }
    row.into_any_element()
}

/// 单选组（RadioButton）：圆环指示 + 标签，组内互斥。用于小集合枚举筛选
///（与 segmented 的区别：radio 表达「状态筛选」，segmented 表达「模式切换」）。
pub fn radio_group<T: 'static, V: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(&str, V)],
    selected: V,
    theme: Theme,
    cx: &Context<T>,
    on_select: impl Fn(&mut T, V, &mut Window, &mut Context<T>) + 'static,
) -> AnyElement {
    let mut row = div().flex().items_center().gap_1();
    let on_select = std::rc::Rc::new(on_select);
    for (i, (label, value)) in options.iter().enumerate() {
        let value = *value;
        let is_sel = value == selected;
        let on_select = on_select.clone();
        let mut item = div()
            .id((id, i))
            .flex()
            .items_center()
            .gap(px(5.))
            .px(px(6.))
            .h(px(22.))
            .rounded_md()
            .cursor_pointer()
            .child(radio_dot(is_sel, theme))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(if is_sel { theme.text } else { theme.muted }))
                    .child(label.to_string()),
            )
            .on_click(cx.listener(move |this: &mut T, _ev: &gpui::ClickEvent, window, cx| {
                on_select(this, value, window, cx);
            }));
        item = if is_sel {
            item.bg(rgba((theme.border << 8) | 0x14))
        } else {
            item.hover(|s| s.bg(rgba((theme.muted << 8) | 0x0F)))
        };
        row = row.child(item);
    }
    row.into_any_element()
}

/// 单选组（App 上下文版）：面板关联函数等无 `Context<T>` 的渲染路径用。
pub fn radio_group_app<V: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(&str, V)],
    selected: V,
    theme: Theme,
    on_pick: impl Fn(V, &mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    let mut row = div().flex().items_center().gap_1();
    for (i, (label, value)) in options.iter().enumerate() {
        let value = *value;
        let is_sel = value == selected;
        let on_pick = on_pick.clone();
        let mut item = div()
            .id((id, i))
            .flex()
            .items_center()
            .gap(px(5.))
            .px(px(6.))
            .h(px(22.))
            .rounded_md()
            .cursor_pointer()
            .child(radio_dot(is_sel, theme))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(if is_sel { theme.text } else { theme.muted }))
                    .child(label.to_string()),
            )
            .on_click(move |_ev: &gpui::ClickEvent, window, cx| {
                on_pick(value, window, cx);
            });
        item = if is_sel {
            item.bg(rgba((theme.border << 8) | 0x14))
        } else {
            item.hover(|s| s.bg(rgba((theme.muted << 8) | 0x0F)))
        };
        row = row.child(item);
    }
    row.into_any_element()
}

/// 圆形单选指示器：12px 圆环；选中时中心 6px 强调色实点。
fn radio_dot(selected: bool, theme: Theme) -> impl IntoElement {
    let ring = div()
        .size(px(12.))
        .flex_none()
        .rounded_full()
        .border_1()
        .border_color(rgb(if selected { theme.accent } else { theme.border }));
    if selected {
        ring.flex().items_center().justify_center().child(
            div().size(px(6.)).rounded_full().bg(rgb(theme.accent)),
        )
    } else {
        ring
    }
}
