use super::*;
use crate::ui::{
    network::{button, Target},
    text_input::{bordered, single_line},
};
use atlas_core::network as wire;
use atlas_model::network::{Profile, Protocol, RemotePath};
use std::sync::Arc;
use zeroize::Zeroizing;

pub(super) struct Form {
    old: Option<Profile>,
    pub(super) protocol: Option<Protocol>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    secret: Entity<InputState>,
    initial: Entity<InputState>,
    key: Entity<InputState>,
    remember: bool,
    advanced: bool,
    policy: bool,
    target: Target,
    resume: Option<RemotePath>,
}
impl Form {
    pub(super) fn new(p: Option<&Profile>, w: &mut Window, c: &mut Context<App>) -> Self {
        Self {
            old: p.cloned(),
            protocol: p.map(|p| p.protocol),
            port: single_line(
                w,
                c,
                "Default",
                p.filter(|p| p.port != p.protocol.port())
                    .map_or_else(String::new, |p| p.port.to_string()),
            ),
            user: single_line(w, c, "Username", p.map_or("", |p| &p.user)),
            secret: c.new(|c| {
                InputState::new(w, c)
                    .masked(true)
                    .placeholder(if p.is_some_and(|p| p.remember) {
                        "Blank keeps saved secret for same login"
                    } else {
                        "Password or key passphrase"
                    })
            }),
            initial: single_line(
                w,
                c,
                "Initial directory",
                p.map_or("/", |p| p.initial.as_str()),
            ),
            key: single_line(
                w,
                c,
                "Private key file (optional)",
                p.and_then(|p| p.key_file.as_ref()?.to_str()).unwrap_or(""),
            ),
            remember: p.is_some_and(|p| p.remember),
            policy: p.is_some_and(|p| p.ftp_no_replace),
            advanced: false,
            target: Target::Here,
            resume: None,
        }
    }
    pub(super) fn focus(&self, w: &Window, c: &gpui::App) -> Option<FocusHandle> {
        [
            &self.port,
            &self.user,
            &self.secret,
            &self.initial,
            &self.key,
        ]
        .iter()
        .map(|e| e.read(c).focus_handle(c))
        .find(|f| f.is_focused(w))
    }
    pub(super) fn protocol_row(&self, c: &mut Context<App>) -> AnyElement {
        let mut body = v_flex().gap_1();
        for (n, options) in [
            vec![
                ("SMB", None),
                ("FTP", Some(Protocol::Explicit)),
                ("SFTP", Some(Protocol::Sftp)),
            ],
            vec![
                ("None", Some(Protocol::Ftp)),
                ("Explicit TLS", Some(Protocol::Explicit)),
                ("Implicit TLS", Some(Protocol::Implicit)),
            ],
        ]
        .into_iter()
        .enumerate()
        {
            if n == 1 && matches!(self.protocol, None | Some(Protocol::Sftp)) {
                break;
            }
            let mut row = h_flex().gap_1();
            for (name, p) in options {
                if p.is_none() && self.old.is_some() {
                    continue;
                }
                let active = if name == "FTP" {
                    matches!(self.protocol,Some(v) if v!=Protocol::Sftp)
                } else {
                    p == self.protocol
                };
                row = row.child(
                    div()
                        .rounded_md()
                        .when(active, |d| {
                            d.bg(c.theme().accent)
                                .text_color(c.theme().accent_foreground)
                        })
                        .child(button(name, c, move |a, w, c| {
                            let Some(e) = a.network_editor.as_mut() else {
                                return;
                            };
                            if let Some(f) = e.form.as_mut() {
                                if f.protocol.is_none() != p.is_none() {
                                    e.path = Some(single_line(
                                        w,
                                        c,
                                        if p.is_none() {
                                            r"\\server\share"
                                        } else {
                                            "Hostname"
                                        },
                                        "",
                                    ));
                                }
                                f.protocol = p;
                                f.policy = false;
                                e.error = None;
                            }
                            c.notify();
                        })),
                );
            }
            body = body.child(row);
        }
        body.when(self.protocol == Some(Protocol::Ftp), |b| {
            b.child(
                div()
                    .text_xs()
                    .text_color(c.theme().danger)
                    .child("Unencrypted FTP exposes credentials and files."),
            )
        })
        .into_any_element()
    }
    pub(super) fn fields(&self, c: &mut Context<App>) -> AnyElement {
        let p = self.protocol.unwrap();
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(format!("Port ({})", p.port()))
                    .child(div().flex_1().child(bordered(&self.port))),
            )
            .child(bordered(&self.user))
            .child(bordered(&self.secret))
            .child(
                h_flex()
                    .child(button(
                        if self.remember {
                            "✓ Remember credentials"
                        } else {
                            "□ Remember credentials"
                        },
                        c,
                        |a, _, c| a.change_form(c, |f| f.remember = !f.remember),
                    ))
                    .child(button(
                        if self.advanced {
                            "Advanced ▴"
                        } else {
                            "Advanced ▾"
                        },
                        c,
                        |a, _, c| a.change_form(c, |f| f.advanced = !f.advanced),
                    )),
            )
            .when(self.advanced, |b| {
                b.child(bordered(&self.initial))
                    .when(p == Protocol::Sftp, |b| b.child(bordered(&self.key)))
                    .when(p != Protocol::Sftp, |b| {
                        b.child(button(
                            if self.policy {
                                "✓ Server forbids rename overwrite"
                            } else {
                                "□ Server forbids rename overwrite"
                            },
                            c,
                            |a, _, c| a.change_form(c, |f| f.policy = !f.policy),
                        ))
                    })
            })
            .into_any_element()
    }
}
impl App {
    fn change_form(&mut self, c: &mut Context<Self>, f: impl FnOnce(&mut Form)) {
        if let Some(form) = self.network_editor.as_mut().and_then(|e| e.form.as_mut()) {
            f(form);
            c.notify();
        }
    }
    pub(crate) fn edit_native(
        &mut self,
        p: Profile,
        target: Target,
        resume: Option<RemotePath>,
        w: &mut Window,
        c: &mut Context<Self>,
    ) {
        let mut f = Form::new(Some(&p), w, c);
        f.target = target;
        f.resume = resume;
        self.network_editor = Some(NetworkEditor {
            form: Some(f),
            target: SidebarEdit::AddNetwork,
            label: single_line(w, c, "Display name", p.name),
            path: Some(single_line(w, c, "Hostname", p.host)),
            error: None,
        });
        c.notify();
    }
    pub(crate) fn remove_native(&mut self, p: Profile, c: &mut Context<Self>) {
        self.disconnect_network(&p.id, c);
        let mut prefs = self.state.profiles.active().scoped::<SidebarFeature>();
        prefs.connections.retain(|q| q.id != p.id);
        self.save_sidebar_preferences(&prefs);
        self.store_login(p, None, c);
    }
    fn store_login(&mut self, p: Profile, secret: Option<wire::Secret>, c: &mut Context<Self>) {
        // Serialize updates for this login, including a rapid Save → Connect.
        let (done, rx) = tokio::sync::watch::channel(false);
        let previous = self.net.credential_updates.insert(p.id.clone(), rx);
        let job = self.rt.spawn(async move {
            if let Some(mut previous) = previous {
                let _ = previous.wait_for(|ready| *ready).await;
            }
            let result = match secret {
                Some(s) => wire::save_secret(p, s).await,
                None => wire::forget(p).await,
            };
            if result.is_ok() {
                done.send_replace(true);
            }
            result
        });
        c.spawn(async move |weak, c| {
            if !matches!(job.await, Ok(Ok(()))) {
                let _ = weak.update(c, |a, c| {
                    a.toast_error("Could not update saved credentials".into());
                    c.notify();
                });
            }
        })
        .detach();
    }
    pub(super) fn submit_native(&mut self, connect: bool, w: &mut Window, c: &mut Context<Self>) {
        let e = self.network_editor.as_mut().unwrap();
        let f = e.form.as_ref().unwrap();
        let protocol = f.protocol.unwrap();
        let read = |i: &Entity<InputState>| i.read(c).value().to_string();
        let host = read(e.path.as_ref().unwrap()).trim().to_owned();
        let name = read(&e.label);
        let port = read(&f.port);
        let key = read(&f.key);
        let initial = match RemotePath::parse(&read(&f.initial)) {
            Ok(v) => v,
            Err(m) => {
                e.error = Some(m);
                return;
            }
        };
        let p = Profile {
            id: f.old.as_ref().map_or_else(wire::new_id, |p| p.id.clone()),
            protocol,
            port: if port.is_empty() {
                protocol.port()
            } else {
                port.parse().unwrap_or(0)
            },
            name: if name.trim().is_empty() {
                host.clone()
            } else {
                name
            },
            host,
            user: read(&f.user),
            initial,
            remember: f.remember,
            key_file: (protocol == Protocol::Sftp && !key.is_empty()).then(|| key.into()),
            ftp_no_replace: protocol != Protocol::Sftp && f.policy,
        };
        if let Err(m) = p.validate() {
            e.error = Some(m);
            return;
        }
        let secret = Arc::new(Zeroizing::new(read(&f.secret)));
        if secret.chars().any(char::is_control) {
            e.error = Some("Control characters are not supported");
            return;
        }
        let same = f.old.as_ref().is_some_and(|old| {
            old.host == p.host
                && old.port == p.port
                && old.protocol == p.protocol
                && old.user == p.user
                && old.key_file == p.key_file
        });
        let keep = same && p.remember && secret.is_empty() && f.old.as_ref().unwrap().remember;
        let target = f.target;
        let initial = f.resume.clone().unwrap_or_else(|| p.initial.clone());
        let old = f.old.clone();
        self.network_editor = None;
        self.disconnect_network(&p.id, c);
        if let Some(old) = old.filter(|p| p.remember && !same) {
            self.store_login(old, None, c);
        }
        if !keep {
            self.store_login(p.clone(), p.remember.then(|| secret.clone()), c);
        }
        let mut prefs = self.state.profiles.active().scoped::<SidebarFeature>();
        prefs.connections.retain(|q| q.id != p.id);
        prefs.connections.push(p.clone());
        self.save_sidebar_preferences(&prefs);
        if connect {
            self.open_network(p, initial, target, (!keep).then_some(secret), w, c);
        }
        c.notify();
    }
}
