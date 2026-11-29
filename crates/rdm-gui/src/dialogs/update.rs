//! "A new version of RDM is available": shows what changed, downloads the
//! installer and asks the app to restart into the new version.

use egui::{Context, Id, RichText};
use rdm_core::{Engine, InstallHandle, Update, UpdateCheck, current_version};

use super::{button_row, window};
use crate::app::Command;

pub struct UpdateDialog {
    state: State,
}

enum State {
    /// "Help > Check for updates": waiting for GitHub.
    Checking(UpdateCheck),
    UpToDate,
    Failed(String, Option<String>),
    Available(Update),
    Downloading(Update, InstallHandle),
}

impl UpdateDialog {
    /// The user asked: the dialog shows every outcome, also "up to date".
    pub fn check(engine: &Engine) -> Self {
        Self {
            state: State::Checking(engine.check_update(true)),
        }
    }

    /// An automatic check found `update`.
    pub fn available(update: Update) -> Self {
        Self {
            state: State::Available(update),
        }
    }

    pub fn show(&mut self, ctx: &Context, engine: &Engine, commands: &mut Vec<Command>) -> bool {
        self.poll(ctx);
        let mut open = true;
        window(ctx, "RDM update".into(), Id::unique("update"), 0).show(ctx, |ui| {
            ui.set_width(420.0);
            let next = match &mut self.state {
                State::Checking(_) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Looking for a new version...");
                    });
                    button_row(ui, |ui| open = !ui.button("Cancel").clicked());
                    None
                }
                State::UpToDate => {
                    ui.label(format!(
                        "You have the newest version of RDM ({}).",
                        current_version()
                    ));
                    button_row(ui, |ui| open = !ui.button("OK").clicked());
                    None
                }
                State::Failed(error, page) => {
                    ui.label(RichText::new("The update did not work.").strong());
                    ui.label(error.as_str());
                    button_row(ui, |ui| {
                        open = !ui.button("Close").clicked();
                        if let Some(page) = page
                            && ui.button("Open download page").clicked()
                        {
                            let _ = open::that_detached(page.as_str());
                            open = false;
                        }
                    });
                    None
                }
                State::Available(update) => available(ui, engine, update, &mut open),
                State::Downloading(update, handle) => {
                    ui.label(format!("Downloading RDM {}...", update.version));
                    ui.add(
                        egui::ProgressBar::new(handle.progress().unwrap_or(0.0)).show_percentage(),
                    );
                    match handle.result() {
                        Some(Ok(())) => {
                            commands.push(Command::InstallUpdate(update.clone()));
                            open = false;
                            None
                        }
                        Some(Err(e)) => Some(State::Failed(e, Some(update.page.clone()))),
                        None => {
                            ctx.request_repaint_after(std::time::Duration::from_millis(200));
                            None
                        }
                    }
                }
            };
            if let Some(next) = next {
                self.state = next;
            }
        });
        open
    }

    fn poll(&mut self, ctx: &Context) {
        let State::Checking(check) = &mut self.state else {
            return;
        };
        self.state = match check.try_take() {
            None => {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
                return;
            }
            Some(Ok(Some(update))) => State::Available(update),
            Some(Ok(None)) => State::UpToDate,
            Some(Err(e)) => State::Failed(format!("Could not reach GitHub: {e}"), None),
        };
    }
}

/// What is new, and the buttons to install, postpone or skip it.
fn available(
    ui: &mut egui::Ui,
    engine: &Engine,
    update: &Update,
    open: &mut bool,
) -> Option<State> {
    ui.label(
        RichText::new(format!("RDM {} is available", update.version))
            .heading()
            .strong(),
    );
    ui.label(format!("You have version {}.", current_version()));
    if !update.notes.is_empty() {
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .max_height(180.0)
            .auto_shrink([false, true])
            .show(ui, |ui| ui.label(update.notes.as_str()));
    }
    ui.add_space(4.0);
    if update.can_install() {
        ui.weak(
            "RDM closes, installs the new version and starts again. Running downloads \
             are paused and keep their progress.",
        );
    }
    let mut next = None;
    button_row(ui, |ui| {
        if update.can_install() {
            if ui.button("Update now").clicked() {
                next = Some(State::Downloading(
                    update.clone(),
                    engine.download_update(update),
                ));
            }
        } else if ui.button("Open download page").clicked() {
            let _ = open::that_detached(update.page.as_str());
            *open = false;
        }
        if ui.button("Later").clicked() {
            *open = false;
        }
        if ui.button("Skip this version").clicked() {
            engine.set_settings(rdm_core::Settings {
                skipped_version: Some(update.version.clone()),
                ..engine.settings()
            });
            *open = false;
        }
    });
    next
}
