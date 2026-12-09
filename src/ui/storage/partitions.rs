use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::DialogButtonProps;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Sizable, WindowExt, h_flex};
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div, px,
};

use crate::storage::partitions::{self, Target};
use crate::ui::widgets::Card;

pub struct LayoutChanged;
impl gpui_kit::EventEmitter<LayoutChanged> for Partitions {}

pub struct Partitions {
    targets: Vec<Target>,
    size: Entity<InputState>,
    busy: bool,
    message: String,
}

impl Partitions {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            targets: vec![],
            size: cx.new(|cx| InputState::new(window, cx).placeholder("Size in MiB")),
            busy: false,
            message: String::new(),
        }
    }

    fn refresh(&mut self, result: String, cx: &mut Context<Self>) {
        self.targets.clear();
        self.busy = true;
        self.message = format!("{result} Reading the disk layout…");
        cx.notify();
        cx.spawn(async move |this, cx| {
            let targets = cx.background_spawn(async { partitions::list() }).await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.message = match targets {
                    Ok(rows) if rows.is_empty() => format!(
                        "{result} No writable GPT disk has shrinkable NTFS or unallocated space."
                    ),
                    Ok(rows) => {
                        this.targets = rows;
                        result
                    }
                    Err(e) => format!("{result} Couldn't read the disk layout. {e}"),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn review(&mut self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        let plan = match target.plan(&self.size.read(cx).value()) {
            Ok(p) => p,
            Err(e) => {
                self.message = e;
                cx.notify();
                return;
            }
        };
        let view = cx.entity().downgrade();
        let action = target.action();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let plan = plan.clone();
            let view = view.clone();
            dialog.title(plan.summary())
                .description("This changes the disk layout. Back up important files and keep your BitLocker recovery key before continuing.")
                .button_props(DialogButtonProps::default().ok_text(action).ok_variant(ButtonVariant::Danger).show_cancel(true))
                .on_ok(move |_, _, cx| {
                    let plan = plan.clone();
                    view.update(cx, |this, cx| {
                        if this.busy { return }
                        this.busy = true;
                        this.targets.clear();
                        this.message = "Updating the disk layout…".into();
                        cx.notify();
                        cx.spawn(async move |this, cx| {
                            let result = cx.background_spawn(async move { plan.apply() }).await
                                .unwrap_or_else(|e| format!("Windows reported an error. {e}"));
                            this.update(cx, |this, cx| {
                                cx.emit(LayoutChanged);
                                this.refresh(result, cx);
                            }).ok();
                        }).detach();
                    }).ok();
                    true
                })
        });
    }
}

impl Render for Partitions {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut card = Card::new().title("Prepare space for dual boot")
            .child(div().text_sm().child("Shrink an NTFS volume to leave space for an installer, or create an unformatted partition in existing free space."));
        card = card.child(
            Button::new("disk-management")
                .label("Open Windows Disk Management…")
                .small()
                .ghost()
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Err(err) = crate::windows_shell::open_disk_management() {
                        this.message = err;
                        cx.notify();
                    }
                })),
        );
        if !crate::recovery::is_elevated() {
            card = card.child(
                Button::new("partition-admin")
                    .label("Open Storage as Administrator")
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !crate::recovery::relaunch_elevated(crate::app::Page::Storage) {
                            this.message =
                                "Administrator access was cancelled or unavailable.".into();
                            cx.notify();
                        }
                    })),
            );
        } else {
            card = card.trailing(
                Button::new("partition-refresh")
                    .label("Inspect disks")
                    .small()
                    .outline()
                    .loading(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.busy {
                            this.refresh(String::new(), cx);
                        }
                    })),
            );
        }
        if !self.targets.is_empty() {
            card = card.child(
                h_flex()
                    .gap_2()
                    .child("Size (MiB)")
                    .child(Input::new(&self.size).small().w(px(140.))),
            );
        }
        for (i, t) in self.targets.iter().enumerate() {
            let target = t.clone();
            card = card.child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(div().flex_1().child(format!(
                        "{} · up to {} MiB",
                        t.label(),
                        t.max_mib()
                    )))
                    .child(
                        Button::new(("partition-review", i))
                            .label(t.action())
                            .small()
                            .outline()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.review(&target, window, cx)
                            })),
                    ),
            );
        }
        if !self.message.is_empty() {
            card = card.child(div().text_sm().child(self.message.clone()));
        }
        card
    }
}
