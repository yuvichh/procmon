use gpui_kit::component::button::{Button, ButtonVariant};
use gpui_kit::component::dialog::DialogButtonProps;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Sizable, WindowExt, h_flex};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled,
    Window, div, px,
};

use crate::storage::reclaim::{self, Leftover};
use crate::ui::widgets::Card;
use crate::units::Bytes;

/// The installer Procmon for Windows left on the disk when it installed
/// this system over the whole of it, and the way to get its space back.
pub struct Installer {
    found: Option<Leftover>,
    password: Entity<InputState>,
    busy: bool,
    message: String,
}

impl Installer {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let this = Self {
            found: None,
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("Disk password")
            }),
            busy: false,
            message: String::new(),
        };
        cx.spawn(async move |this, cx| {
            let found = cx.background_spawn(async { reclaim::find() }).await;
            this.update(cx, |this, cx| {
                this.found = found;
                cx.notify();
            })
            .ok();
        })
        .detach();
        this
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(found) = self.found.clone() else {
            return;
        };
        if found.locked && self.password.read(cx).value().is_empty() {
            self.message = "Enter the password this disk is unlocked with.".into();
            cx.notify();
            return;
        }
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let size = Bytes(found.bytes).decimal();
            dialog
                .title(format!("Remove the installer from {}?", found.disk))
                .description(if found.grows {
                    format!("Its two partitions and its boot entry are deleted, and this system grows into the {size} and any unused space after them. This cannot be undone.")
                } else {
                    format!("Its two partitions and its boot entry are deleted. The {size} are left unallocated. This cannot be undone.")
                })
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Remove installer")
                        .ok_variant(ButtonVariant::Danger)
                        .show_cancel(true),
                )
                .on_ok(move |_, _, cx| {
                    view.update(cx, |this, cx| this.remove(cx)).ok();
                    true
                })
        });
    }

    fn remove(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.message.clear();
        let password = self.password.read(cx).value().to_string();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (result, found) = cx
                .background_spawn(async move { (reclaim::remove(&password), reclaim::find()) })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.found = found;
                this.message = result.unwrap_or_else(|reason| reason);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for Installer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Nothing to show on a computer that was not installed this way.
        if self.found.is_none() && self.message.is_empty() {
            return div().into_any_element();
        }
        let mut card = Card::new().title("Installer left on the disk");
        if let Some(found) = &self.found {
            let size = Bytes(found.bytes).decimal();
            card = card.child(div().text_sm().child(if found.grows {
                format!(
                    "This system was installed from two partitions Procmon made on {}. They still take {size}. Remove them to give that space to this system.",
                    found.disk
                )
            } else {
                format!(
                    "This system was installed from two partitions Procmon made on {}. They still take {size}.",
                    found.disk
                )
            }));
            let mut row = h_flex().gap_2().flex_wrap();
            if found.locked {
                row = row.child(Input::new(&self.password).small().w(px(220.)));
            }
            card = card.child(
                row.child(
                    Button::new("leftover-remove")
                        .label("Remove installer…")
                        .small()
                        .outline()
                        .loading(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if !this.busy {
                                this.confirm(window, cx)
                            }
                        })),
                ),
            );
        }
        if !self.message.is_empty() {
            card = card.child(div().text_sm().child(self.message.clone()));
        }
        let card: AnyElement = card.into_any_element();
        card
    }
}
