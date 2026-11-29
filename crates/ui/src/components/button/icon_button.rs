use gpui::{
    AnyView, App, ClickEvent, CursorStyle, DefiniteLength, ElementId, Hsla, SharedString, Window,
    prelude::*,
};

use ::svg::IconAsset;

use super::{ButtonCommon, ButtonLike, ButtonSize, ButtonVariant, SelectableButton};

use crate::{
    Clickable, Color, Disableable, FixedWidth, Icon, IconSize, IconWithIndicator, Indicator,
    Toggleable, VisibleOnHover,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IconButtonShape {
    Square,
    #[default]
    Wide,
}

#[derive(IntoElement)]
pub struct IconButton {
    base: ButtonLike,
    shape: IconButtonShape,
    icon_size: IconSize,
    icon: IconAsset,
    selected_icon: Option<IconAsset>,
    icon_color: Color,
    selected_icon_color: Option<Color>,
    hover_icon_color: Option<Color>,
    indicator: Option<Indicator>,
}

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: IconAsset) -> Self {
        let id = id.into();
        let mut this = Self {
            base: ButtonLike::new(id.clone()),
            shape: IconButtonShape::default(),
            icon_size: IconSize::default(),
            icon,
            selected_icon: None,
            icon_color: Color::Default,
            selected_icon_color: None,
            hover_icon_color: None,
            indicator: None,
        };
        this.base.base = this
            .base
            .base
            .debug_selector(|| format!("ICON_BUTTON-{id}"));
        this
    }

    pub fn icon_size(mut self, icon_size: IconSize) -> Self {
        self.icon_size = icon_size;
        self
    }

    pub fn height(mut self, height: impl Into<DefiniteLength>) -> Self {
        self.base = self.base.height(height);
        self
    }

    pub fn shape(mut self, shape: IconButtonShape) -> Self {
        self.shape = shape;
        self
    }

    pub fn icon_color(mut self, icon_color: Color) -> Self {
        self.icon_color = icon_color;
        self
    }

    pub fn selected_icon_color(mut self, selected_icon_color: impl Into<Option<Color>>) -> Self {
        self.selected_icon_color = selected_icon_color.into();
        self
    }

    pub fn hover_icon_color(mut self, hover_icon_color: impl Into<Option<Color>>) -> Self {
        self.hover_icon_color = hover_icon_color.into();
        self
    }

    pub fn selected_icon(mut self, selected_icon: impl Into<Option<IconAsset>>) -> Self {
        self.selected_icon = selected_icon.into();
        self
    }

    pub fn indicator(mut self, indicator: Indicator) -> Self {
        self.indicator = Some(indicator);
        self
    }
}

impl Disableable for IconButton {
    fn disabled(mut self, disabled: bool) -> Self {
        self.base = self.base.disabled(disabled);
        self
    }
}

impl Toggleable for IconButton {
    fn toggle_state(mut self, selected: bool) -> Self {
        self.base = self.base.toggle_state(selected);
        self
    }
}

impl SelectableButton for IconButton {
    fn selected_background(mut self, background: Hsla) -> Self {
        self.base = self.base.selected_background(background);
        self
    }
}

impl Clickable for IconButton {
    fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.base = self.base.on_click(handler);
        self
    }

    fn cursor_style(mut self, cursor_style: CursorStyle) -> Self {
        self.base = self.base.cursor_style(cursor_style);
        self
    }
}

impl FixedWidth for IconButton {
    fn width(mut self, width: impl Into<DefiniteLength>) -> Self {
        self.base = self.base.width(width);
        self
    }

    fn full_width(mut self) -> Self {
        self.base = self.base.full_width();
        self
    }
}

impl ButtonCommon for IconButton {
    fn id(&self) -> &ElementId {
        self.base.id()
    }

    fn tooltip(mut self, tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self {
        self.base = self.base.tooltip(tooltip);
        self
    }

    fn variant(mut self, variant: ButtonVariant) -> Self {
        self.base = self.base.variant(variant);
        self
    }

    fn size(mut self, size: ButtonSize) -> Self {
        self.base = self.base.size(size);
        self
    }
}

impl VisibleOnHover for IconButton {
    fn visible_on_hover(mut self, group_name: impl Into<SharedString>) -> Self {
        self.base = self.base.visible_on_hover(group_name);
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let is_disabled = self.base.disabled;
        let is_selected = self.base.selected && !is_disabled;

        let icon = self
            .selected_icon
            .filter(|_| is_selected)
            .unwrap_or(self.icon);

        let icon_color = if is_selected {
            self.selected_icon_color.unwrap_or(Color::Selected)
        } else {
            self.icon_color
        };

        let hover_icon_color = self.hover_icon_color.filter(|_| !is_disabled);

        let icon_element = Icon::new(icon)
            .size(self.icon_size)
            .color(icon_color)
            .group_hover_color("button-like", hover_icon_color);

        self.base
            .map(|this| match self.shape {
                IconButtonShape::Square => {
                    let size = self.icon_size.square(window, cx);
                    this.width(size).height(size)
                }
                IconButtonShape::Wide => this,
            })
            .child(match self.indicator {
                Some(indicator) => {
                    IconWithIndicator::new(icon_element, Some(indicator)).into_any_element()
                }
                None => icon_element.into_any_element(),
            })
    }
}
