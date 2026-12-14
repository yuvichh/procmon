use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::DialogButtonProps;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, Sizable, WindowExt, h_flex};
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, PathPromptOptions, Render,
    Styled, Task, Window, div, px,
};

use crate::installer::{self, Image, Plan, Progress, Stage, Staged};
use crate::storage::partitions::{self, Target};
use crate::ui::widgets::{Card, Meter};
use crate::units::Bytes;

pub struct LayoutChanged;
impl gpui_kit::EventEmitter<LayoutChanged> for Installer {}

/// Puts an installer image on the internal disk and starts it, no USB drive.
pub struct Installer {
    image: Option<Image>,
    targets: Vec<Target>,
    staged: Option<Staged>,
    /// Secure Boot is on, which an install over the whole disk cannot
    /// start under.
    secure_boot: bool,
    space: Entity<InputState>,
    /// Reading the image or the disk layout.
    busy: bool,
    /// The copy under way, with the task that redraws its progress.
    run: Option<(Arc<Progress>, Task<()>)>,
    message: String,
}

impl Installer {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            image: None,
            targets: vec![],
            staged: None,
            secure_boot: false,
            space: cx.new(|cx| InputState::new(window, cx).placeholder("GB")),
            busy: false,
            run: None,
            message: String::new(),
        };
        // An installer added earlier can be started or removed right away.
        if installer::is_uefi() && crate::recovery::is_elevated() {
            this.refresh(String::new(), cx);
        }
        this
    }

    fn idle(&self) -> bool {
        !self.busy && self.run.is_none()
    }

    fn choose(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.pop() else { return };
            let inspected = cx
                .background_spawn(async move { installer::inspect(&path, installer::loader()) })
                .await;
            this.update(cx, |this, cx| match inspected {
                Ok(image) => {
                    this.image = Some(image);
                    this.refresh(String::new(), cx);
                }
                Err(reason) => {
                    this.image = None;
                    this.message = reason;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reads the disk layout again, keeping `result` as the message.
    fn refresh(&mut self, result: String, cx: &mut Context<Self>) {
        self.targets.clear();
        self.busy = true;
        self.message = result.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (staged, targets, secure_boot) = cx
                .background_spawn(async {
                    (
                        installer::staged(),
                        partitions::list(),
                        // Asked again before anything is changed.
                        installer::secure_boot().unwrap_or(false),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.secure_boot = secure_boot;
                match (staged, targets) {
                    (Ok(staged), Ok(targets)) => {
                        this.staged = staged;
                        this.targets = targets;
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        this.message = format!("{result} Couldn't read the disk layout. {e}");
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn review(&mut self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        let Some(image) = &self.image else { return };
        let plan = Plan::new(image, target, &self.space.read(cx).value());
        self.confirm(plan, window, cx);
    }

    /// Reviews an install over the whole of disk `disk`.
    fn review_whole(&mut self, disk: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(image) = &self.image else { return };
        let plan = Plan::whole_on(image, &self.targets, disk);
        self.confirm(plan, window, cx);
    }

    fn confirm(&mut self, plan: Result<Plan, String>, window: &mut Window, cx: &mut Context<Self>) {
        let plan = match plan {
            Ok(plan) => plan,
            Err(reason) => {
                self.message = reason;
                cx.notify();
                return;
            }
        };
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let plan = plan.clone();
            let view = view.clone();
            dialog
                .title(plan.summary())
                .description(plan.detail())
                .button_props(
                    DialogButtonProps::default()
                        .ok_text(plan.action())
                        .ok_variant(ButtonVariant::Danger)
                        .show_cancel(true),
                )
                .on_ok(move |_, _, cx| {
                    let plan = plan.clone();
                    view.update(cx, |this, cx| this.start(plan, cx)).ok();
                    true
                })
        });
    }

    /// Asks once more, then restarts into an installer that erases `disk`.
    fn confirm_erase(&mut self, staged: Staged, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let staged = staged.clone();
            dialog
                .title(format!("Restart and erase Disk {}?", staged.disk))
                .description("The computer restarts and asks one last time. Press Y there, and Windows and every file on this disk are deleted for good, then the new system installs itself. Any other key starts Windows again, which may then ask for your BitLocker recovery key.")
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Restart")
                        .ok_variant(ButtonVariant::Danger)
                        .show_cancel(true),
                )
                .on_ok(move |_, _, cx| {
                    let staged = staged.clone();
                    view.update(cx, |this, cx| this.restart_into(staged, cx)).ok();
                    true
                })
        });
    }

    fn restart_into(&mut self, staged: Staged, cx: &mut Context<Self>) {
        self.change(
            move || {
                staged.arm()?;
                installer::restart()?;
                Ok("Restarting…".into())
            },
            cx,
        )
    }

    fn start(&mut self, plan: Plan, cx: &mut Context<Self>) {
        if !self.idle() {
            return;
        }
        let progress = Arc::new(Progress::default());
        self.targets.clear();
        self.message.clear();
        let worker = progress.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { plan.apply(&worker) })
                .await
                .unwrap_or_else(|reason| reason);
            this.update(cx, |this, cx| {
                this.run = None;
                cx.emit(LayoutChanged);
                this.refresh(result, cx);
            })
            .ok();
        })
        .detach();
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(300))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        self.run = Some((progress, ticker));
        cx.notify();
    }

    /// Runs a short disk or firmware change off the UI thread, then reads
    /// the layout again.
    fn change(
        &mut self,
        work: impl FnOnce() -> Result<String, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if !self.idle() {
            return;
        }
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { work() })
                .await
                .unwrap_or_else(|reason| reason);
            this.update(cx, |this, cx| {
                cx.emit(LayoutChanged);
                this.refresh(result, cx);
            })
            .ok();
        })
        .detach();
    }

    fn confirm_remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .title("Remove the installer from the disk?")
                .description("Its two partitions and its boot entry are deleted. A system you already installed from it is not touched.")
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Remove installer")
                        .ok_variant(ButtonVariant::Danger)
                        .show_cancel(true),
                )
                .on_ok(move |_, _, cx| {
                    view.update(cx, |this, cx| this.change(installer::remove, cx))
                        .ok();
                    true
                })
        });
    }

    fn render_progress(&self, progress: &Progress, cx: &mut Context<Self>) -> impl IntoElement {
        let (done, total) = progress.bytes();
        let amount = format!("{} of {}", Bytes(done).decimal(), Bytes(total).decimal());
        let status = match progress.stage() {
            _ if progress.is_cancelled() => "Cancelling…".to_string(),
            Stage::Preparing => "Making room on the disk…".to_string(),
            Stage::Copying => format!("Copying the installer · {amount}"),
            Stage::Checking => format!("Checking the copy · {amount}"),
            Stage::Registering => "Adding the boot entry…".to_string(),
            Stage::Verifying => format!("Checking the image · {amount}"),
        };
        let copying = matches!(
            progress.stage(),
            Stage::Copying | Stage::Checking | Stage::Verifying
        );
        let mut row = h_flex()
            .gap_3()
            .child(div().flex_1().text_sm().child(status));
        if copying && !progress.is_cancelled() {
            row = row.child(
                Button::new("installer-cancel")
                    .label("Cancel")
                    .small()
                    .outline()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some((progress, _)) = &this.run {
                            progress.cancel();
                            cx.notify();
                        }
                    })),
            );
        }
        let bar =
            Meter::single(Bytes(done).ratio_of(Bytes(total)), cx.theme().primary).height(px(6.));
        div().flex().flex_col().gap_2().child(row).child(bar)
    }
}

impl Render for Installer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut card = Card::new()
            .title("Install from an ISO without a USB drive")
            .child(div().text_sm().child("Choose a Linux installer image. Procmon makes room on the disk, copies the installer beside Windows and starts it on the next restart."));
        if !installer::is_uefi() {
            return card.child(div().text_sm().child(
                "This computer starts in legacy BIOS mode. Starting an installer from the internal disk needs UEFI.",
            ));
        }
        if !crate::recovery::is_elevated() {
            card = card.child(
                Button::new("installer-admin")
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
            if !self.message.is_empty() {
                card = card.child(div().text_sm().child(self.message.clone()));
            }
            return card;
        }
        let idle = self.idle();
        card = card.trailing(
            Button::new("installer-choose")
                .label(if self.image.is_some() {
                    "Choose another ISO…"
                } else {
                    "Choose ISO…"
                })
                .small()
                .outline()
                .loading(self.busy)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.idle() {
                        this.choose(cx);
                    }
                })),
        );
        if let Some(image) = &self.image {
            let mut parts = vec![image.file_name(), Bytes(image.size).decimal().to_string()];
            parts.extend(image.label.clone());
            card = card.child(div().text_sm().child(parts.join(" · ")));
            if let Some(caution) = image.caution() {
                card = card.child(div().text_sm().child(caution));
            }
        }
        if let Some((progress, _)) = &self.run {
            card = card.child(self.render_progress(progress, cx));
        } else if let Some(staged) = self.staged.clone() {
            let size = Bytes(staged.bytes).decimal();
            let (found, restart) =
                if staged.whole {
                    (
                        format!(
                            "An installer is on Disk {0} ({size}). Starting it erases Disk {0}.",
                            staged.disk
                        ),
                        Button::new("installer-restart")
                            .label("Restart and erase…")
                            .small()
                            .danger()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.idle() {
                                    this.confirm_erase(staged.clone(), window, cx)
                                }
                            })),
                    )
                } else {
                    (
                        format!("An installer is on Disk {} ({size}).", staged.disk),
                        Button::new("installer-restart")
                            .label("Restart into the installer")
                            .small()
                            .primary()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.restart_into(staged.clone(), cx)
                            })),
                    )
                };
            card = card.child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(div().flex_1().text_sm().child(found))
                    .child(restart)
                    .child(
                        Button::new("installer-remove")
                            .label("Remove installer…")
                            .small()
                            .ghost()
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.idle() {
                                    this.confirm_remove(window, cx)
                                }
                            })),
                    ),
            );
        } else if let Some(image) = &self.image
            && let Some(release) = image.release
            && idle
        {
            // This image installs over a whole disk, not beside Windows.
            card = card.child(div().text_sm().child(format!(
                "{} takes a whole disk: Windows and everything else on it is erased. The disk is encrypted, and you choose its password when the new system first starts.",
                release.name
            )));
            if self.secure_boot {
                card = card.child(div().text_sm().child(installer::SECURE_BOOT));
            }
            let mut disks: Vec<(u32, &str)> = self
                .targets
                .iter()
                .map(|target| (target.disk, target.name.as_str()))
                .collect();
            disks.dedup_by_key(|(disk, _)| *disk);
            for (disk, name) in disks.iter().copied() {
                let plan = Plan::whole_on(image, &self.targets, disk);
                let mut row = h_flex().gap_2().flex_wrap();
                row = match &plan {
                    Ok(_) => row.child(div().flex_1().child(format!("Disk {disk} · {name}"))),
                    Err(reason) => row.child(
                        div()
                            .flex_1()
                            .child(format!("Disk {disk} · {name} · {reason}")),
                    ),
                };
                if plan.is_ok() && !self.secure_boot {
                    row = row.child(
                        Button::new(("installer-erase", disk as usize))
                            .label("Erase disk and install…")
                            .small()
                            .outline()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.review_whole(disk, window, cx)
                            })),
                    );
                }
                card = card.child(row);
            }
            if self.targets.is_empty() && self.message.is_empty() {
                card = card.child(
                    div()
                        .text_sm()
                        .child("No writable GPT disk has shrinkable NTFS or unallocated space."),
                );
            }
        } else if let Some(image) = &self.image
            && image.installs_beside()
            && idle
        {
            if !self.targets.is_empty() {
                card = card.child(
                    h_flex()
                        .gap_2()
                        .child("Space for the new system (GB)")
                        .child(Input::new(&self.space).small().w(px(100.))),
                );
            }
            for (index, target) in self.targets.iter().enumerate() {
                let room = installer::room(image, target);
                let mut row =
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(div().flex_1().child(if room == 0 {
                            format!("{} · too small for this installer", target.label())
                        } else {
                            format!("{} · up to {room} GB", target.label())
                        }));
                if room > 0 {
                    let target = target.clone();
                    row = row.child(
                        Button::new(("installer-review", index))
                            .label(if target.is_volume() {
                                "Shrink and add installer"
                            } else {
                                "Add installer here"
                            })
                            .small()
                            .outline()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.review(&target, window, cx)
                            })),
                    );
                }
                card = card.child(row);
            }
            if self.targets.is_empty() && self.message.is_empty() {
                card = card.child(
                    div()
                        .text_sm()
                        .child("No writable GPT disk has shrinkable NTFS or unallocated space."),
                );
            }
        }
        if !self.message.is_empty() {
            card = card.child(div().text_sm().child(self.message.clone()));
        }
        card
    }
}
