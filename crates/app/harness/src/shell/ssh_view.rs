//! The SSH hosts dialog: the hosts with what is known of them (sessions, harnesses, login,
//! the last error), looking at one again, removing one, and adding a host: the address, an optional key of its own or a password, and a probe
//! that must answer before the host joins the environments. Keys stay where they are; the
//! application stores only the path, never the user's `~/.ssh/config`. A password goes to
//! the system's store (see `envs::secret`). A host whose key ssh does not know shows its
//! fingerprints, and its keys go to Bowyer's own file of host keys once the user trusts them.
//! A key that changed in that file is offered for replacement the same way, with a warning;
//! one in the user's own files is theirs to remove.

use std::path::PathBuf;
use std::sync::Arc;

use envs::{Environment, HostKeys, LocalEnvironment, SshEnvironment};
use ui_kit::prelude::*;
use ui_kit::*;

use super::Shell;
use crate::i18n::t;

pub(super) struct SshForm {
    pub host: TextField,
    pub password: TextField,
    /// Whether the keys go to the password field rather than the address.
    pub in_password: bool,
    /// The ways to sign in the chip goes through, and the chosen one.
    pub ways: Vec<SignIn>,
    pub way: usize,
    /// The probe running, by its number: its answer counts only while this form still
    /// waits for that very probe (not after Cancel, nor in a form opened again).
    pub busy: Option<u64>,
    pub message: Option<(bool, String)>,
    /// The keys of a host ssh does not know, waiting for the user to trust them.
    pub unknown_keys: Option<HostKeys>,
    /// Whether those keys take the place of a changed key in Bowyer's own file.
    pub key_changed: bool,
    /// The keys of `ways` that have a passphrase, found after the form opens: choosing one
    /// asks for its passphrase, kept like a password.
    pub locked_keys: Vec<PathBuf>,
    /// The host whose page shows; `None` is the form that adds one.
    pub selected: Option<String>,
    /// Whether the page of the host asks before removing it.
    pub confirm_remove: bool,
    /// The hosts of `~/.ssh/config`, offered when adding one and named on a host's page.
    pub config_hosts: Vec<envs::SshHost>,
}

/// Numbers the probes of the form.
static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// How a new host signs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SignIn {
    /// The SSH config and the agent decide.
    Config,
    /// A password kept in the system's store, where the system keeps passwords.
    Password,
    /// A private key of `~/.ssh`.
    Key(PathBuf),
}

impl SshForm {
    /// The chosen way needs a secret typed: a password, or the passphrase of a locked key.
    fn uses_secret(&self) -> bool {
        match self.ways.get(self.way) {
            Some(SignIn::Password) => true,
            Some(SignIn::Key(key)) => self.locked_keys.contains(key),
            _ => false,
        }
    }

    /// How a way reads in the chip and the list: a locked key says it asks a passphrase.
    fn way_label(&self, way: &SignIn) -> String {
        match way {
            // Under the "Sign-in" heading: the ways without a label of their own.
            SignIn::Key(key) if self.locked_keys.contains(key) => format!("{} · {}", t("ssh.by_key").replace("{key}", &file_name(key)), t("ssh.with_passphrase")),
            SignIn::Key(key) => t("ssh.by_key").replace("{key}", &file_name(key)),
            SignIn::Password => t("ssh.by_password").to_owned(),
            SignIn::Config => t("ssh.by_config").to_owned(),
        }
    }

    /// Picks a way from the list.
    fn choose(&mut self, way: usize) {
        self.way = way.min(self.ways.len().saturating_sub(1));
        self.in_password = self.uses_secret();
        self.unknown_keys = None;
        self.message = None;
    }

    /// The locked key the secret is the passphrase of.
    fn locked_key(&self) -> Option<&PathBuf> {
        match self.ways.get(self.way) {
            Some(SignIn::Key(key)) if self.locked_keys.contains(key) => Some(key),
            _ => None,
        }
    }
}

/// The hosts of the user's `~/.ssh/config`, read and never written. `Include` and `Match`
/// are not followed: these are hints.
fn config_hosts() -> Vec<envs::SshHost> {
    let Ok(home) = LocalEnvironment::new().home() else { return Vec::new() };
    let text = std::fs::read_to_string(PathBuf::from(home).join(".ssh").join("config")).unwrap_or_default();
    envs::read_ssh_config(&text)
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Private keys in `~/.ssh`: files with a `.pub` sibling.
fn private_keys() -> Vec<PathBuf> {
    let Ok(home) = LocalEnvironment::new().home() else { return Vec::new() };
    let dir = PathBuf::from(home).join(".ssh");
    let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut keys: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_none() && path.with_extension("pub").is_file())
        .collect();
    keys.sort();
    keys
}

impl Shell {
    /// The concrete SSH environment of a host, with its key.
    pub(super) fn ssh_env(&self, host: &str) -> Option<SshEnvironment> {
        self.ssh_hosts.iter().find(|ssh| ssh.host == host).cloned()
    }

    /// Opens the SSH hosts dialog: on the form that adds a host when `add`, else on the
    /// first host.
    pub(super) fn open_ssh_hosts(&mut self, add: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.ssh_form.is_none() {
            let mut ways = vec![SignIn::Config];
            if envs::secret::supported() {
                ways.push(SignIn::Password);
            }
            let keys = private_keys();
            ways.extend(keys.iter().cloned().map(SignIn::Key));
            // Which keys have a passphrase, found in the background (`ssh-keygen` takes a
            // moment per locked key); only with a store to keep the passphrase in.
            if envs::secret::supported() && !keys.is_empty() {
                let task = cx.background_spawn(async move {
                    keys.into_iter().filter(|key| envs::key_has_passphrase(std::path::Path::new("ssh"), key)).collect::<Vec<_>>()
                });
                cx.spawn(async move |this, cx| {
                    let locked = task.await;
                    this.update(cx, |this, cx| {
                        if let Some(form) = &mut this.ssh_form {
                            form.locked_keys = locked;
                            form.in_password = form.in_password && form.uses_secret();
                            cx.notify();
                        }
                    })
                    .ok();
                })
                .detach();
            }
            self.ssh_form = Some(SshForm {
                host: TextField::from_text(""),
                password: TextField::from_text(""),
                in_password: false,
                ways,
                way: 0,
                busy: None,
                message: None,
                unknown_keys: None,
                key_changed: false,
                locked_keys: Vec::new(),
                selected: None,
                confirm_remove: false,
                config_hosts: config_hosts(),
            });
        }
        let first = (!add).then(|| self.ssh_hosts.first().map(|ssh| ssh.host.clone())).flatten();
        self.select_ssh_host(first, cx);
        self.ssh_focus.focus(window, cx);
        cx.notify();
    }

    /// Closes the dialog; a host being reached is not added.
    pub(super) fn close_ssh_hosts(&mut self, cx: &mut Context<Self>) {
        self.ssh_form = None;
        cx.notify();
    }

    /// Shows the page of a host, or the form that adds one; its harnesses are asked for.
    fn select_ssh_host(&mut self, host: Option<String>, cx: &mut Context<Self>) {
        if let Some(host) = &host {
            self.want_versions(&model::EnvId::ssh(host), false, cx);
        }
        if let Some(form) = &mut self.ssh_form {
            form.selected = host;
            form.confirm_remove = false;
        }
        cx.notify();
    }

    /// Where a host stands: being read, failed with a short reason, or read with its
    /// sessions.
    pub(super) fn host_state(&self, host: &str) -> HostState {
        let env = model::EnvId::ssh(host);
        if let Some((_, (error, _))) = self.scan_failures.iter().find(|((id, _), _)| *id == env) {
            return HostState::Failed(super::scan_problem(error));
        }
        if self.scans_running.iter().any(|(id, _)| *id == env) {
            return HostState::Reading;
        }
        HostState::Ready(self.summaries.iter().filter(|s| s.key.env == env).count())
    }

    /// Reads one host again: its sessions and its harnesses.
    fn check_ssh_host(&mut self, host: &str, cx: &mut Context<Self>) {
        let env_id = model::EnvId::ssh(host);
        let Some(env) = self.envs.iter().find(|env| env.id() == env_id).cloned() else { return };
        self.scan_failures.retain(|(id, _), _| *id != env_id);
        for source in history::builtin_sources() {
            self.scan_source(env.clone(), source, cx);
        }
        self.want_versions(&env_id, true, cx);
        cx.notify();
    }

    /// Removes a host the user confirmed, and shows the next one or the form.
    fn remove_ssh_host(&mut self, host: &str, cx: &mut Context<Self>) {
        self.remove_ssh(host, cx);
        let next = self.ssh_hosts.first().map(|ssh| ssh.host.clone());
        self.select_ssh_host(next, cx);
    }

    /// Forgets a host: its sessions leave the tree. Nothing on the host changes, and adding
    /// it again brings them back.
    pub(super) fn remove_ssh(&mut self, host: &str, cx: &mut Context<Self>) {
        let id = model::EnvId::ssh(host);
        // Its password leaves the system's store with it; a locked keyring may ask to
        // unlock, which must not hold the window.
        let forgotten = host.to_owned();
        cx.background_spawn(async move {
            let _ = envs::secret::remove(&forgotten);
        })
        .detach();
        {
            let mut library = self.lib();
            let _ = library.remove_ssh_environment(host);
            for source in history::builtin_sources() {
                let _ = library.store_scan(&id.0, source.harness().id(), &[]);
            }
        }
        self.ssh_hosts.retain(|ssh| ssh.host != host);
        self.envs.retain(|env| env.id() != id);
        self.scan_failures.retain(|(env, _), _| *env != id);
        // Its terminals and the memory's tunnel go with it, and its token stops working.
        self.close_terminals_of(|owner| owner.env == id, cx);
        self.drop_memory_link(host);
        if self.open.as_ref().is_some_and(|open| open.summary.key.env == id) {
            self.open = None;
            self.selected = None;
        }
        self.status = Some(format!("{host}: {}", t("ssh.removed")));
        self.reload(cx);
    }

    fn ssh_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let adding = self.ssh_form.as_ref().is_some_and(|form| form.selected.is_none());
        match event.keystroke.key.as_str() {
            "enter" if adding => self.connect_ssh(cx),
            "escape" => match &mut self.ssh_form {
                Some(form) if form.confirm_remove => form.confirm_remove = false,
                // Escape while a host is being reached cancels that first.
                Some(form) if form.busy.is_some() => {
                    form.busy = None;
                    form.message = None;
                }
                _ => self.ssh_form = None,
            },
            _ if !adding => return,
            "tab" => {
                if let Some(form) = &mut self.ssh_form
                    && form.uses_secret()
                {
                    form.in_password = !form.in_password;
                }
            }
            _ => {
                let Some(form) = &mut self.ssh_form else { return };
                if form.in_password && form.uses_secret() {
                    // A password never leaves its field through the clipboard.
                    let modifiers = event.keystroke.modifiers;
                    let copy = (modifiers.control || modifiers.platform) && matches!(event.keystroke.key.as_str(), "c" | "x");
                    if !copy && !form.password.key_with_clipboard(event, false, cx) {
                        return;
                    }
                } else if !form.host.key_with_clipboard(event, false, cx) {
                    return;
                }
                form.unknown_keys = None;
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn connect_ssh(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.ssh_form else { return };
        let host = form.host.text.trim().to_owned();
        if host.is_empty() || form.busy.is_some() {
            return;
        }
        let password = form.uses_secret().then(|| form.password.text.clone());
        let locked_key = form.locked_key().map(|key| file_name(key));
        if password.as_deref() == Some("") {
            form.in_password = true;
            let needed = match &locked_key {
                Some(key) => t("ssh.passphrase_needed").replace("{key}", key),
                None => t("ssh.password_needed").to_owned(),
            };
            form.message = Some((false, needed));
            cx.notify();
            return;
        }
        let identity = match form.ways.get(form.way) {
            Some(SignIn::Key(key)) => Some(key.clone()),
            _ => None,
        };
        // Keys the user agreed to trust go to Bowyer's own file before the probe.
        if let Some(keys) = form.unknown_keys.take()
            && let Err(error) = SshEnvironment::trust_host_keys(&keys)
        {
            form.message = Some((false, error.to_string()));
            cx.notify();
            return;
        }
        let attempt = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        form.busy = Some(attempt);
        form.message = Some((true, t("ssh.probing").to_owned()));
        let ssh = SshEnvironment::new(&host).with_identity(identity.clone()).with_password(password.is_some());
        let probe = ssh.clone();
        let task = cx.background_spawn(async move {
            // The askpass program reads the password from the store, so it goes there first;
            // a failed probe puts back what was kept before.
            let before = envs::secret::load(&probe.host);
            if let Some(password) = &password {
                envs::secret::store(&probe.host, password).map_err(|error| (error.to_string(), None))?;
            }
            let answer = probe.probe().map_err(|error| error.to_string());
            match answer {
                Ok(answer) => {
                    if password.is_none() {
                        // A host that signs in with a key keeps no password.
                        let _ = envs::secret::remove(&probe.host);
                    }
                    Ok((answer, before))
                }
                Err(error) => {
                    if password.is_some() {
                        let _ = match &before {
                            Some(old) => envs::secret::store(&probe.host, old),
                            None => envs::secret::remove(&probe.host),
                        };
                    }
                    // An unknown host key, or a changed one in Bowyer's own file: its
                    // fingerprints, for the user to compare.
                    let keys = (envs::is_unknown_host_key(&error) || envs::changed_key_is_own(&error)).then(|| probe.scan_host_keys());
                    Err((error, keys))
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.ssh_form.as_ref().and_then(|form| form.busy) != Some(attempt) {
                    // Cancelled while probing: the host is not added, and the store keeps
                    // what it kept before.
                    if let Ok((_, before)) = result {
                        let host = host.clone();
                        cx.background_spawn(async move {
                            let _ = match before {
                                Some(old) => envs::secret::store(&host, &old),
                                None => envs::secret::remove(&host),
                            };
                        })
                        .detach();
                    }
                    return;
                }
                match result {
                    Ok((answer, _)) => {
                        let identity_text = identity.as_ref().map(|p| p.to_string_lossy().into_owned());
                        let _ = this.lib().add_ssh_environment(&host, &host, identity_text.as_deref());
                        // A host added again drops its old sessions to the host, which may
                        // sign in another way.
                        if let Some(old) = this.ssh_hosts.iter().find(|known| known.host == host) {
                            old.close_sessions();
                        }
                        this.ssh_hosts.retain(|known| known.host != host);
                        this.ssh_hosts.push(ssh.clone());
                        this.envs.retain(|env| env.id() != ssh.id());
                        this.envs.push(Arc::new(ssh));
                        // The dialog stays, on the page of the new host.
                        if let Some(form) = &mut this.ssh_form {
                            form.busy = None;
                            form.message = None;
                            form.unknown_keys = None;
                            form.host = TextField::from_text("");
                            form.password = TextField::from_text("");
                            form.in_password = false;
                        }
                        this.status = Some(format!("{host}: {answer}"));
                        this.rescan(cx);
                        this.select_ssh_host(Some(host.clone()), cx);
                    }
                    Err((error, keys)) => {
                        if let Some(form) = &mut this.ssh_form {
                            form.busy = None;
                            let changed = envs::changed_key_is_own(&error);
                            match keys {
                                Some(Ok(keys)) => {
                                    form.message = Some(if changed {
                                        (false, t("ssh.changed_key").to_owned())
                                    } else {
                                        (true, t("ssh.unknown_key").to_owned())
                                    });
                                    form.unknown_keys = Some(keys);
                                    form.key_changed = changed;
                                }
                                Some(Err(scan)) => {
                                    form.message = Some((false, model::shorten(&format!("{error}\n{}: {scan}", t("ssh.keyscan_failed")), 300)));
                                }
                                None => {
                                    // A changed key in the user's own file: ssh's long warning
                                    // would be cut before the file it names.
                                    let misdirected = super::misdirected_text(&error);
                                    let text = match envs::changed_host_key_files(&error).first() {
                                        // The name leads to a stranger's machine: nothing
                                        // about its key or password would help.
                                        _ if misdirected.is_some() => misdirected.unwrap_or_default(),
                                        Some(file) => t("ssh.changed_key_elsewhere").replace("{file}", file),
                                        // A locked key the host turned away: a wrong
                                        // passphrase, or a key the host does not know.
                                        None if locked_key.is_some() && envs::refused_sign_in(&error).is_some() => t("ssh.passphrase_refused")
                                            .replace("{host}", &host)
                                            .replace("{key}", locked_key.as_deref().unwrap_or_default()),
                                        // The host's sshd lets no password in: no password
                                        // typed here would help.
                                        None if ssh.password && envs::host_takes_no_password(&error) => {
                                            t("ssh.password_off").replace("{host}", &host)
                                        }
                                        // A key from ssh config or the agent the host turned
                                        // away: one with a passphrase cannot answer here.
                                        None if !ssh.password && envs::host_takes_no_password(&error) => {
                                            t("ssh.keys_refused").replace("{host}", &host)
                                        }
                                        None => model::shorten(&error, 240),
                                    };
                                    form.message = Some((false, text));
                                }
                            }
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The SSH hosts dialog over the window: the hosts on the left, the chosen one or the
    /// form that adds one on the right.
    pub(super) fn render_ssh_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = *cx.global::<Theme>();
        let form = self.ssh_form.as_ref()?;
        let selected = form.selected.clone();
        let busy = form.busy.is_some();
        let viewport = window.viewport_size();
        // The size of the settings window, so the two look alike.
        let width = (f32::from(viewport.width) - 80.).clamp(640., 1040.);
        let height = (f32::from(viewport.height) - 100.).clamp(440., 820.);
        let list = self.render_ssh_list(&theme, selected.as_deref(), cx);
        let (title, body) = match &selected {
            Some(host) => (host.clone(), self.render_ssh_host(host, &theme, cx)),
            None => (t("ssh.add").to_owned(), self.render_ssh_add(window, &theme, cx)),
        };
        let close = div()
            .id("ssh-dialog-close")
            .flex_none()
            .size(px(26.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .text_size(px(17.))
            .text_color(theme.error)
            .cursor_pointer()
            .hover(|style| style.bg(theme.error.opacity(0.15)))
            .child("×")
            .tooltip(|_, cx| tooltip(t("ssh.close"), Some("Esc".into()), cx))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close_ssh_hosts(cx)));
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .h(px(52.))
            .px(px(22.))
            .border_b_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).text_size(px(15.)).child(title))
            .child(close);
        let content = div()
            .id("ssh-dialog-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(div().max_w(px(640.)).px(px(24.)).py(px(18.)).flex().flex_col().gap(px(18.)).child(body));
        Some(
            div()
                .id("ssh-dialog-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(hsla(0., 0., 0., 0.45))
                .occlude()
                // A click beside the dialog closes it, but not while a host is being reached:
                // that would cancel it by accident.
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    if !busy {
                        this.close_ssh_hosts(cx);
                    }
                }))
                .child(
                    island(&theme)
                        .id("ssh-dialog")
                        .track_focus(&self.ssh_focus)
                        .on_key_down(cx.listener(Self::ssh_key))
                        .w(px(width))
                        .h(px(height))
                        .flex()
                        .flex_row()
                        .bg(theme.editor_bg)
                        .shadow(popup_shadow(&theme))
                        .text_size(px(13.))
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.ssh_focus.focus(window, cx);
                        }))
                        .child(list)
                        .child(div().flex_1().min_w_0().h_full().flex().flex_col().child(header).child(content)),
                )
                .into_any_element(),
        )
    }

    /// The hosts, each a card with its state, and the way to add one.
    fn render_ssh_list(&self, theme: &Theme, selected: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let theme = *theme;
        let hosts: Vec<(String, String, HostState)> = self.ssh_hosts.iter().map(|ssh| (ssh.host.clone(), sign_in_of(ssh), self.host_state(&ssh.host))).collect();
        let count = hosts.len();
        let cards = hosts.into_iter().enumerate().map(|(ix, (host, how, state))| {
            let chosen = selected == Some(host.as_str());
            let (dot, line) = state_line(&state, &theme);
            let target = host.clone();
            div()
                .id(("ssh-host-card", ix))
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .cursor_pointer()
                .when(chosen, |this| this.bg(theme.selection_inactive))
                .when(!chosen, |this| this.hover(|style| style.bg(theme.hover)))
                .child(icon("toolwindows/services", &theme))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(host))
                        .child(div().truncate().text_size(px(11.5)).text_color(theme.text_muted).child(how))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(11.5))
                                .child(div().flex_none().size(px(7.)).rounded_full().bg(dot))
                                .child(div().truncate().text_color(if matches!(state, HostState::Failed(_)) { theme.error } else { theme.text_secondary }).child(line)),
                        ),
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.select_ssh_host(Some(target.clone()), cx)))
        });
        let adding = selected.is_none();
        let add = div()
            .id("ssh-host-add")
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(10.))
            .h(px(36.))
            .rounded(px(8.))
            .cursor_pointer()
            .text_color(theme.accent)
            .when(adding, |this| this.bg(theme.selection_inactive))
            .when(!adding, |this| this.hover(|style| style.bg(theme.hover)))
            .child(div().w(px(16.)).text_center().text_size(px(16.)).child("+"))
            .child(div().text_size(px(13.)).child(t("settings.add_host")))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.select_ssh_host(None, cx)));
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(290.))
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_end()
                    .gap(px(8.))
                    .h(px(52.))
                    .px(px(20.))
                    .pb(px(14.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_size(px(15.)).child(t("settings.hosts")))
                    .child(div().text_size(px(12.)).text_color(theme.text_muted).child(count.to_string())),
            )
            .child(
                div()
                    .id("ssh-host-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .when(count == 0, |this| this.child(div().px(px(10.)).py(px(8.)).text_size(px(12.5)).text_color(theme.text_muted).child(t("settings.no_hosts"))))
                    .children(cards),
            )
            .child(div().flex_none().p(px(10.)).border_t_1().border_color(theme.border).child(add))
            .into_any_element()
    }

    /// What is known of a host: its sessions, harnesses, login and the last error, with a
    /// way to look again and to remove it.
    fn render_ssh_host(&mut self, host: &str, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let theme = *theme;
        let Some(ssh) = self.ssh_env(host) else { return div().into_any_element() };
        let env = model::EnvId::ssh(host);
        let state = self.host_state(host);
        let failure = self.scan_failures.iter().find(|((id, _), _)| *id == env).map(|(_, (error, _))| error.clone());
        let failed = failure.is_some();
        // What ssh said beyond the short line above, and what it usually means.
        let detail = failure.as_deref().and_then(super::scan_detail);
        let hint = failure.as_deref().and_then(super::scan_hint);
        let entry = self.ssh_form.as_ref().and_then(|form| form.config_hosts.iter().find(|entry| entry.alias == host).cloned());
        // A host out of reach has no answer of its own about the login, only the same error.
        let login = (!failed && !self.login_unknown(&env)).then(|| self.login_line(&env)).flatten().map(|who| (who, self.pays_by_key(&env)));
        let confirm = self.ssh_form.as_ref().is_some_and(|form| form.confirm_remove);
        // The harnesses whose program is there, and those whose sessions are there even
        // without it (a program out of the PATH ssh gives).
        let mut found: Vec<(model::HarnessKind, Option<String>)> = self.harness_versions.found(&env).map(|found| found.iter().map(|(harness, version)| (harness.clone(), version.clone())).collect()).unwrap_or_default();
        for summary in self.summaries.iter().filter(|s| s.key.env == env) {
            if !found.iter().any(|(harness, _)| *harness == summary.key.harness) {
                found.push((summary.key.harness.clone(), None));
            }
        }
        let mut harnesses: Vec<(String, Option<String>, usize)> = found
            .into_iter()
            .map(|(harness, version)| {
                let sessions = self.summaries.iter().filter(|s| s.key.env == env && s.key.harness == harness).count();
                (harness.label().to_owned(), version, sessions)
            })
            .collect();
        harnesses.sort();

        let field = |label: &str, value: String, color: Hsla| {
            div()
                .flex()
                .gap(px(16.))
                .py(px(3.))
                .text_size(px(12.5))
                .child(div().flex_none().w(px(150.)).text_color(theme.text_muted).child(label.to_owned()))
                .child(div().flex_1().min_w_0().text_color(color).child(value))
        };
        let (dot, line) = state_line(&state, &theme);
        let status = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .rounded(px(10.))
            .border_1()
            .border_color(if failed { theme.error.opacity(0.5) } else { theme.border })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_none().size(px(9.)).rounded_full().bg(dot))
                    .child(div().font_weight(FontWeight::MEDIUM).child(line)),
            )
            .children(detail.map(|detail| {
                div()
                    .id("ssh-host-error")
                    .max_h(px(200.))
                    .overflow_y_scroll()
                    .font_family(super::MONO)
                    .text_size(px(11.))
                    .text_color(theme.text_secondary)
                    .child(detail)
            }))
            .children(hint.map(|hint| div().text_size(px(12.5)).text_color(theme.text_secondary).child(hint)));
        let details = div()
            .flex()
            .flex_col()
            .child(field(t("ssh.address"), host.to_owned(), theme.text))
            .children(entry.map(|entry| {
                let mut target = entry.hostname.clone().unwrap_or_else(|| entry.alias.clone());
                if let Some(user) = &entry.user {
                    target = format!("{user}@{target}");
                }
                if let Some(port) = entry.port {
                    target = format!("{target}:{port}");
                }
                field(t("ssh.config_entry"), target, theme.text)
            }))
            .child(field(t("ssh.sign_in"), sign_in_value(&ssh), theme.text))
            .children(login.map(|(line, keyed)| field(t("ssh.claude_login"), line, if keyed { theme.warning_mark } else { theme.text })));
        let harness_list = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(theme.text_secondary).child(t("ssh.harnesses")))
            .when(harnesses.is_empty(), |this| this.child(div().text_size(px(12.5)).text_color(theme.text_muted).child(t("ssh.no_harnesses"))))
            .child(div().flex().flex_wrap().gap(px(6.)).children(harnesses.into_iter().map(|(name, version, sessions)| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(26.))
                    .px(px(10.))
                    .rounded(px(13.))
                    .bg(theme.hover)
                    .text_size(px(12.))
                    .child(name)
                    .children(version.map(|version| div().text_color(theme.text_muted).child(version)))
                    .child(div().text_color(theme.text_muted).child("·"))
                    .child(div().text_color(theme.text_secondary).child(sessions_text(sessions)))
            })));
        let check_target = host.to_owned();
        let remove_target = host.to_owned();
        let actions = if confirm {
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .p(px(12.))
                .rounded(px(10.))
                .border_1()
                .border_color(theme.error.opacity(0.5))
                .child(div().text_size(px(12.5)).child(t("ssh.remove_question").replace("{host}", host)))
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            action_button("ssh-remove-yes", t("ssh.remove_yes"), &theme)
                                .bg(theme.error)
                                .border_color(theme.error)
                                .text_color(theme.over_accent)
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.remove_ssh_host(&remove_target, cx))),
                        )
                        .child(action_button("ssh-remove-no", t("theme.cancel"), &theme).hover(|style| style.bg(theme.hover)).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            if let Some(form) = &mut this.ssh_form {
                                form.confirm_remove = false;
                            }
                            cx.notify();
                        }))),
                )
        } else {
            div()
                .flex()
                .gap(px(8.))
                .child(action_button("ssh-check", t("ssh.check"), &theme).hover(|style| style.bg(theme.hover)).on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.check_ssh_host(&check_target, cx))))
                .child(action_button("ssh-remove", t("ssh.remove"), &theme).text_color(theme.error).hover(|style| style.bg(theme.error.opacity(0.12))).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    if let Some(form) = &mut this.ssh_form {
                        form.confirm_remove = true;
                    }
                    cx.notify();
                })))
        };
        div().flex().flex_col().gap(px(18.)).child(status).child(details).child(harness_list).child(actions).into_any_element()
    }

    /// The form that adds a host: its address, a hint from the SSH config, the way to sign
    /// in, and the probe's answer.
    fn render_ssh_add(&mut self, window: &mut Window, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let theme = *theme;
        let focused = self.ssh_focus.is_focused(window);
        let added: Vec<String> = self.ssh_hosts.iter().map(|ssh| ssh.host.clone()).collect();
        let Some(form) = self.ssh_form.as_ref() else { return div().into_any_element() };
        let uses_password = form.uses_secret();
        let placeholder = if form.locked_key().is_some() { t("ssh.passphrase") } else { t("ssh.password") };
        let in_host = focused && !(uses_password && form.in_password);
        let in_password = focused && uses_password && form.in_password;
        let busy = form.busy.is_some();
        let trusting = form.unknown_keys.is_some();
        let replacing = trusting && form.key_changed;
        let fingerprints: Vec<String> = form.unknown_keys.as_ref().map(|keys| keys.fingerprints.clone()).unwrap_or_default();
        let suggestions: Vec<(String, String)> = form
            .config_hosts
            .iter()
            .filter(|entry| !added.contains(&entry.alias) && entry.alias != form.host.text.trim())
            .map(|entry| {
                let target = match (&entry.user, &entry.hostname) {
                    (Some(user), Some(name)) => format!("{user}@{name}"),
                    (None, Some(name)) => name.clone(),
                    (Some(user), None) => format!("{user}@{}", entry.alias),
                    (None, None) => String::new(),
                };
                (entry.alias.clone(), target)
            })
            .collect();
        let ways: Vec<(usize, String, bool)> = form.ways.iter().enumerate().map(|(ix, way)| (ix, form.way_label(way), ix == form.way)).collect();
        let label = |text: &str| div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(theme.text_secondary).child(text.to_owned());

        let field = div()
            .id("ssh-host")
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                // Enter in the focused form arrives as a click too: only the mouse picks the
                // address over the password.
                if event.is_keyboard() {
                    return;
                }
                if let Some(form) = &mut this.ssh_form {
                    form.in_password = false;
                }
                this.ssh_focus.focus(window, cx);
                cx.notify();
            }))
            .flex()
            .items_center()
            .h(px(34.))
            .px(px(10.))
            .rounded(px(8.))
            .bg(theme.main_bg)
            .border_1()
            .border_color(if in_host { theme.accent } else { theme.border })
            .text_size(px(13.5))
            .when(form.host.text.is_empty() && !in_host, |this| this.child(div().text_color(theme.text_muted).child("user@host")))
            .when(!form.host.text.is_empty() || in_host, |this| {
                this.children(text_field_children(&form.host, theme.text, theme.text, super::text_selection(&theme), theme.caret, 17., in_host))
            });
        let masked = form.password.masked();
        let password_field = uses_password.then(|| {
            div()
                .id("ssh-password")
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    if let Some(form) = &mut this.ssh_form {
                        form.in_password = true;
                    }
                    this.ssh_focus.focus(window, cx);
                    cx.notify();
                }))
                .flex()
                .items_center()
                .h(px(34.))
                .px(px(10.))
                .rounded(px(8.))
                .bg(theme.main_bg)
                .border_1()
                .border_color(if in_password { theme.accent } else { theme.border })
                .text_size(px(13.5))
                .when(masked.text.is_empty() && !in_password, |this| this.child(div().text_color(theme.text_muted).child(placeholder)))
                .when(!masked.text.is_empty() || in_password, |this| {
                    this.children(text_field_children(&masked, theme.text, theme.text, super::text_selection(&theme), theme.caret, 17., in_password))
                })
        });
        let stored = uses_password.then(|| {
            let text = match envs::secret::store_kind() {
                Some(envs::secret::Store::Keychain) => t("ssh.password_stored_keychain"),
                Some(envs::secret::Store::SecretService) => t("ssh.password_stored_keyring"),
                _ => t("ssh.password_stored"),
            };
            div().text_size(px(11.5)).text_color(theme.text_muted).child(text)
        });
        let suggestion_row = (!suggestions.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().text_size(px(11.5)).text_color(theme.text_muted).child(t("ssh.from_config")))
                .child(div().flex().flex_wrap().gap(px(6.)).children(suggestions.into_iter().enumerate().map(|(ix, (alias, target))| {
                    let pick = alias.clone();
                    div()
                        .id(("ssh-config-host", ix))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(13.))
                        .border_1()
                        .border_color(theme.border)
                        .cursor_pointer()
                        .text_size(px(12.))
                        .hover(|style| style.bg(theme.hover))
                        .child(alias)
                        .when(!target.is_empty(), |this| this.child(div().text_color(theme.text_muted).child(target)))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            if let Some(form) = &mut this.ssh_form {
                                form.host = TextField::from_text(&pick);
                                form.in_password = form.uses_secret() && form.in_password;
                                form.unknown_keys = None;
                                form.message = None;
                            }
                            this.ssh_focus.focus(window, cx);
                            cx.notify();
                        }))
                })))
        });
        let way_rows = div().flex().flex_col().gap(px(2.)).children(ways.into_iter().map(|(ix, text, chosen)| {
            div()
                .id(("ssh-way", ix))
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(30.))
                .px(px(10.))
                .rounded(px(7.))
                .cursor_pointer()
                .when(chosen, |this| this.bg(theme.selection_inactive))
                .when(!chosen, |this| this.hover(|style| style.bg(theme.hover)))
                .child(
                    div()
                        .flex_none()
                        .size(px(14.))
                        .rounded_full()
                        .border_1()
                        .border_color(if chosen { theme.accent } else { theme.border })
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(chosen, |this| this.child(div().size(px(7.)).rounded_full().bg(theme.accent))),
                )
                .child(div().min_w_0().truncate().text_size(px(12.5)).child(text))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    if let Some(form) = &mut this.ssh_form {
                        form.choose(ix);
                    }
                    this.ssh_focus.focus(window, cx);
                    cx.notify();
                }))
        }));
        let connect = div()
            .id("ssh-connect")
            .flex_none()
            .h(px(32.))
            .px(px(16.))
            .flex()
            .items_center()
            .rounded(px(8.))
            .bg(if busy { theme.text_disabled } else { theme.accent })
            .text_color(theme.over_accent)
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .when(!busy, |this| this.cursor_pointer())
            .child(if busy {
                t("ssh.probing")
            } else if replacing {
                t("ssh.replace_key")
            } else if trusting {
                t("ssh.trust")
            } else {
                t("ssh.connect")
            })
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.connect_ssh(cx)));
        // Cancel while a host is being reached: it is not added.
        let cancel = busy.then(|| {
            action_button("ssh-cancel", t("theme.cancel"), &theme).hover(|style| style.bg(theme.hover)).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                if let Some(form) = &mut this.ssh_form {
                    form.busy = None;
                    form.message = None;
                }
                cx.notify();
            }))
        });
        let message = form.message.clone().map(|(ok, text)| {
            div()
                .p(px(10.))
                .rounded(px(8.))
                .bg(if ok { theme.hover } else { theme.error.opacity(0.1) })
                .text_size(px(12.))
                .text_color(if ok { theme.text_secondary } else { theme.error })
                .child(text)
        });
        let fingerprint_box = (!fingerprints.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .p(px(10.))
                .rounded(px(8.))
                .border_1()
                .border_color(theme.border)
                .font_family(super::MONO)
                .text_size(px(11.))
                .children(fingerprints.into_iter().map(|fingerprint| div().child(fingerprint)))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(18.))
            .child(div().text_size(px(12.5)).text_color(theme.text_secondary).child(t("ssh.add_hint")))
            .child(div().flex().flex_col().gap(px(8.)).child(label(t("ssh.address"))).child(field).children(suggestion_row))
            .child(div().flex().flex_col().gap(px(8.)).child(label(t("ssh.sign_in"))).child(way_rows).children(password_field).children(stored))
            .children(message)
            .children(fingerprint_box)
            .child(div().flex().justify_end().gap(px(8.)).children(cancel).child(connect))
            .into_any_element()
    }
}

/// How a host signs in, in a few words.
fn sign_in_of(ssh: &SshEnvironment) -> String {
    match &ssh.identity {
        Some(key) => format!("{}: {}", t("ssh.key"), file_name(key)),
        None if ssh.password => t("ssh.password_auth").to_owned(),
        None => t("ssh.key_default").to_owned(),
    }
}

/// The way to sign in as the value of its labelled row: no label of its own.
fn sign_in_value(ssh: &SshEnvironment) -> String {
    match &ssh.identity {
        Some(key) => t("ssh.by_key").replace("{key}", &file_name(key)),
        None if ssh.password => t("ssh.by_password").to_owned(),
        None => t("ssh.by_config").to_owned(),
    }
}

/// Where a host stands, as the list and its page show it.
pub(super) enum HostState {
    Reading,
    Failed(String),
    Ready(usize),
}

/// The colour of a host's dot and its line.
fn state_line(state: &HostState, theme: &Theme) -> (Hsla, String) {
    match state {
        HostState::Reading => (theme.warning_mark, t("ssh.state_reading").to_owned()),
        HostState::Failed(short) => (theme.error, short.clone()),
        HostState::Ready(n) => (theme.success, sessions_text(*n)),
    }
}

/// A button of the dialog with a border.
fn action_button(id: &'static str, label: &str, theme: &Theme) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(30.))
        .px(px(14.))
        .rounded(px(8.))
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .text_size(px(12.5))
        .child(label.to_owned())
}

/// "1 session" or "N sessions".
fn sessions_text(n: usize) -> String {
    if n == 1 { t("ssh.sessions_one").to_owned() } else { t("ssh.sessions_n").replace("{n}", &n.to_string()) }
}
