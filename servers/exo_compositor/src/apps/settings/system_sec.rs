//! Settings pages: Network (§1.8), Accounts (§1.9), Security/Storage (§1.10-1.11), Power & Dev (§1.13, §1.19).

use crate::apps::settings::{SettingsApp, SystemConfig};
use crate::apps::AppAction;
use crate::assets::FontSet;
use crate::telemetry::TelemetryState;
use exo_ui::widgets::{draw_button, draw_toggle};
use exo_ui::{Canvas, Palette, Rect, Theme};

impl SettingsApp {
    pub(crate) fn draw_network(&self, cv: &mut Canvas<'_>, c: Rect, mx: i32, my: i32, pal: &Palette, cfg: &SystemConfig, fonts: &FontSet, t: &TelemetryState) {
        let lang = cfg.lang;
        cv.draw_text(&fonts.lg_bold, c.x + 24, c.y + 18, lang.pick("Réseau (ExoNet)", "Network (ExoNet)"), pal.text_primary);
        cv.draw_text(&fonts.sm, c.x + 24, c.y + 42, lang.pick("Interfaces réseau, et qui a le droit de sortir", "Network interfaces, and who may go out"), pal.text_secondary);

        let net_up = t.services.iter().any(|s| s.name == "network_server" && s.online);
        let iface = Rect::new(c.x + 24, c.y + 74, c.w - 48, 66);
        cv.fill_rounded_rect(iface, 12, pal.card_bg);
        cv.stroke_rounded_rect(iface, 12, pal.border_subtle);
        cv.draw_text(&fonts.md, iface.x + 14, iface.y + 12, "Ethernet (virtio-net / e1000) — DHCP", pal.text_primary);
        cv.draw_text(
            &fonts.sm,
            iface.x + 14,
            iface.y + 36,
            if net_up {
                lang.pick("Serveur ExoNet en ligne • Loopback 127.0.0.1 actif", "ExoNet server online • Loopback 127.0.0.1 active")
            } else {
                lang.pick("Serveur réseau hors ligne", "Network server offline")
            },
            pal.text_secondary,
        );
        let diag_btn = Rect::new(iface.right() - 154, iface.y + 18, 140, 30);
        draw_button(cv, diag_btn, lang.pick("Tester ExoNet", "Test ExoNet"), net_up, diag_btn.contains(mx, my), pal, &fonts.sm);

        // Nothing to click: the policy is signed with the system, and the network server applies it.
        let policy = Rect::new(c.x + 24, c.y + 158, c.w - 48, 92);
        cv.fill_rounded_rect(policy, 12, pal.card_bg);
        cv.stroke_rounded_rect(policy, 12, pal.border_subtle);
        cv.draw_text(&fonts.md, policy.x + 14, policy.y + 12, lang.pick("Qui a le droit de sortir", "Who may go out"), pal.text_primary);
        for (i, line) in [
            lang.pick("Tout programme que la politique signée ne nomme pas est refusé, et le journal le dit.", "Any program that the signed policy does not name is refused, and the journal says so."),
            lang.pick("Elle se change avant la construction du système : config/exonet/pacts.conf", "It is changed before the system is built: config/exonet/pacts.conf"),
        ]
        .into_iter()
        .enumerate()
        {
            cv.draw_text_ellipsis(&fonts.sm, policy.x + 14, policy.y + 40 + 20 * i as i32, line, policy.w - 28, pal.text_secondary);
        }
        let y = c.y + 260;

        // Live ExoNet diagnostic panel (Loopback / Gateway / DNS / External Internet)
        let dcard = Rect::new(c.x + 24, y + 6, c.w - 48, 122);
        cv.fill_rounded_rect(dcard, 12, pal.card_bg);
        cv.stroke_rounded_rect(dcard, 12, pal.border_subtle);
        cv.draw_text(&fonts.md, dcard.x + 14, dcard.y + 10, lang.pick("Diagnostic de connectivité (ICMP / DNS / TCP)", "Connectivity Diagnostic (ICMP / DNS / TCP)"), pal.text_primary);
        if let Some(ref rep) = self.last_net_diag {
            let rows = [
                (rep.loopback_ok, format!("IP {} • Loopback : {}", rep.local_ip, rep.loopback_ms)),
                (rep.dns_ok, format!("DNS {} : {}", rep.dns_ip, rep.dns_detail)),
                (rep.external_ok, format!("Internet externe : {}", rep.external_detail)),
            ];
            let mut dy = dcard.y + 34;
            for (ok, line) in rows {
                cv.fill_circle_aa((dcard.x + 20) as f32, (dy + 7) as f32, 4.0, if ok { pal.success } else { pal.danger });
                cv.draw_text_ellipsis(&fonts.sm, dcard.x + 32, dy, &line, dcard.w - 46, if ok { pal.text_primary } else { pal.warning });
                dy += 20;
            }
        } else {
            cv.draw_text(
                &fonts.sm,
                dcard.x + 14,
                dcard.y + 42,
                lang.pick("Cliquez sur « Tester ExoNet » pour mesurer la passerelle, le DNS et Internet (1.1.1.1).", "Click 'Test ExoNet' to probe gateway, DNS, and external Internet (1.1.1.1)."),
                pal.text_secondary,
            );
            cv.draw_text(
                &fonts.sm,
                dcard.x + 14,
                dcard.y + 68,
                lang.pick("Astuce Terminal : tapez « ping 1.1.1.1 », « ping google.com » ou « nettest ».", "Terminal tip: run 'ping 1.1.1.1', 'ping google.com', or 'nettest'."),
                pal.text_muted,
            );
        }
    }

    pub(crate) fn click_network(&mut self, c: Rect, mx: i32, my: i32) -> AppAction {
        let iface = Rect::new(c.x + 24, c.y + 74, c.w - 48, 66);
        if Rect::new(iface.right() - 154, iface.y + 18, 140, 30).contains(mx, my) {
            let rep = crate::net_diag::run_full_net_diagnostic();
            let toast = rep.summary.clone();
            self.last_net_diag = Some(rep);
            return AppAction::StatusToast(toast);
        }
        AppAction::None
    }

    pub(crate) fn draw_accounts(&self, cv: &mut Canvas<'_>, c: Rect, mx: i32, my: i32, pal: &Palette, cfg: &SystemConfig, fonts: &FontSet) {
        let lang = cfg.lang;
        cv.draw_text(&fonts.lg_bold, c.x + 24, c.y + 18, lang.pick("Session", "Session"), pal.text_primary);
        cv.draw_text(&fonts.sm, c.x + 24, c.y + 42, lang.pick("La personne à la console, et ce qui demande un mot de passe", "Whoever is at the console, and what needs a password"), pal.text_secondary);

        let ucard = Rect::new(c.x + 24, c.y + 74, c.w - 48, 86);
        cv.fill_rounded_rect(ucard, 12, pal.card_bg);
        cv.stroke_rounded_rect(ucard, 12, pal.border_subtle);
        cv.fill_circle_aa(ucard.x as f32 + 40.0, ucard.y as f32 + 43.0, 24.0, pal.accent);
        let init_ch = cfg.username.chars().next().unwrap_or('U').to_ascii_uppercase().to_string();
        let iw = fonts.lg_bold.measure_width(&init_ch);
        cv.draw_text(&fonts.lg_bold, ucard.x + 40 - iw / 2, ucard.y + 32, &init_ch, exo_ui::Color::WHITE);
        cv.draw_text(&fonts.lg_bold, ucard.x + 78, ucard.y + 18, &cfg.username, pal.text_primary);
        cv.draw_text(&fonts.sm, ucard.x + 78, ucard.y + 44, lang.pick("Session locale, sans aucun droit sur le système", "Local session, without any right on the system"), pal.text_secondary);

        let lock_btn = Rect::new(ucard.right() - 180, ucard.y + 26, 164, 34);
        draw_button(cv, lock_btn, lang.pick("Verrouiller (Super+L)", "Lock Screen (Super+L)"), false, lock_btn.contains(mx, my), pal, &fonts.sm);

        let acard = Rect::new(c.x + 24, c.y + 176, c.w - 48, 112);
        cv.fill_rounded_rect(acard, 12, pal.card_bg);
        cv.stroke_rounded_rect(acard, 12, pal.border_subtle);
        cv.draw_text(&fonts.md, acard.x + 14, acard.y + 14, lang.pick("Aucun compte ne peut tout faire", "No account may do everything"), pal.text_primary);
        for (i, line) in [
            lang.pick("Dans la console, `admin` donne un seul droit à une seule commande, contre un mot de passe.", "In the console, `admin` gives one right to one command, for a password."),
            lang.pick("Le même mot de passe ouvre cet écran quand il est verrouillé.", "The same password opens this screen when it is locked."),
            lang.pick("Pour le choisir ou le changer : admin --password", "To choose it or to change it: admin --password"),
        ]
        .into_iter()
        .enumerate()
        {
            cv.draw_text_ellipsis(&fonts.sm, acard.x + 14, acard.y + 38 + 20 * i as i32, line, acard.w - 28, pal.text_secondary);
        }
    }

    pub(crate) fn click_accounts(&self, c: Rect, mx: i32, my: i32) -> AppAction {
        let ucard = Rect::new(c.x + 24, c.y + 74, c.w - 48, 86);
        if Rect::new(ucard.right() - 180, ucard.y + 26, 164, 34).contains(mx, my) { AppAction::LockScreen } else { AppAction::None }
    }

    /// The button that ends the first program that is held.
    fn end_button(c: Rect) -> Rect {
        Rect::new(c.right() - 24 - 14 - 250, c.y + 84, 250, 28)
    }

    pub(crate) fn draw_security_storage(&self, cv: &mut Canvas<'_>, c: Rect, mx: i32, my: i32, pal: &Palette, cfg: &SystemConfig, fonts: &FontSet, t: &TelemetryState) {
        let lang = cfg.lang;
        cv.draw_text(&fonts.lg_bold, c.x + 24, c.y + 18, lang.pick("Sécurité et Stockage", "Security & Storage"), pal.text_primary);
        cv.draw_text(&fonts.sm, c.x + 24, c.y + 42, lang.pick("Ce qu'ExoShield a vu, et les instantanés d'ExoFS", "What ExoShield has seen, and the snapshots of ExoFS"), pal.text_secondary);

        let scard = Rect::new(c.x + 24, c.y + 74, c.w - 48, 150);
        cv.fill_rounded_rect(scard, 12, pal.card_bg);
        cv.stroke_rounded_rect(scard, 12, pal.border_subtle);
        let shield = &t.shield;
        let (text, color) = match (shield.is_there, shield.held.first()) {
            (false, _) => (lang.pick("ExoShield ne répond pas", "ExoShield does not answer").to_string(), pal.danger),
            (true, None) => (lang.pick("ExoShield : rien n'est retenu", "ExoShield: nothing is held").to_string(), pal.success),
            (true, Some(held)) => (format!("ExoShield {} « {} »", lang.pick("retient", "holds"), held.name), pal.warning),
        };
        cv.draw_text_ellipsis(&fonts.md, scard.x + 14, scard.y + 14, &text, scard.w - 292, color);
        if !shield.held.is_empty() {
            let button = Self::end_button(c);
            draw_button(cv, button, lang.pick("Terminer et rendre les fichiers", "End it and give the files back"), true, button.contains(mx, my), pal, &fonts.sm);
        }
        for (i, (name, why)) in shield.alerts.iter().take(4).enumerate() {
            let line = format!("{name} {}", crate::telemetry::shield::reason(*why, lang));
            cv.draw_text_ellipsis(&fonts.sm, scard.x + 14, scard.y + 44 + 19 * i as i32, &line, scard.w - 28, pal.text_secondary);
        }
        cv.draw_text(
            &fonts.sm,
            scard.x + 14,
            scard.y + 124,
            &format!("{} {}", lang.pick("Entrées du journal d'audit du noyau :", "Entries of the audit log of the kernel:"), t.exoledger_entries.max(0)),
            pal.text_muted,
        );

        let fcard = Rect::new(c.x + 24, c.y + 240, c.w - 48, 126);
        cv.fill_rounded_rect(fcard, 12, pal.card_bg);
        cv.stroke_rounded_rect(fcard, 12, pal.border_subtle);
        let used = t.exofs_used_kb / 1024;
        let tot = (t.exofs_total_kb / 1024).max(1);
        cv.draw_text(
            &fonts.md,
            fcard.x + 14,
            fcard.y + 14,
            &format!("{} — {} / {} {}", lang.pick("Volume ExoFS", "ExoFS Volume"), used, tot, lang.pick("Mio utilisés", "MiB used")),
            pal.text_primary,
        );
        let bar = Rect::new(fcard.x + 14, fcard.y + 44, fcard.w - 28, 10);
        cv.fill_rounded_rect(bar, 5, pal.border_subtle);
        let fw = ((bar.w as u64 * used) / tot).clamp(12, bar.w as u64) as i32;
        cv.fill_rounded_rect(Rect::new(bar.x, bar.y, fw, 10), 5, pal.accent);
        cv.draw_text(
            &fonts.sm,
            fcard.x + 14,
            fcard.y + 66,
            &format!("{} {}", t.exofs_snapshots.len(), lang.pick("instantané(s) immuable(s) disponible(s)", "immutable snapshot(s) available")),
            pal.text_secondary,
        );
        let btn = Rect::new(fcard.x + 14, fcard.y + 88, 186, 28);
        draw_button(cv, btn, lang.pick("Créer un instantané", "Create Snapshot"), true, btn.contains(mx, my), pal, &fonts.sm);
    }

    pub(crate) fn click_security_storage(&self, c: Rect, mx: i32, my: i32, t: &TelemetryState) -> AppAction {
        if let Some(held) = t.shield.held.first().filter(|_| Self::end_button(c).contains(mx, my)) {
            return AppAction::EndHeld(held.pid);
        }
        let fcard = Rect::new(c.x + 24, c.y + 240, c.w - 48, 126);
        if Rect::new(fcard.x + 14, fcard.y + 88, 186, 28).contains(mx, my) {
            return AppAction::CreateSnapshot(String::from("settings"));
        }
        AppAction::None
    }

    pub(crate) fn draw_power_dev(&self, cv: &mut Canvas<'_>, c: Rect, mx: i32, my: i32, _theme: &Theme, pal: &Palette, cfg: &SystemConfig, fonts: &FontSet, t: &TelemetryState) {
        let lang = cfg.lang;
        cv.draw_text(&fonts.lg_bold, c.x + 24, c.y + 18, lang.pick("Alimentation, Résilience & Dev", "Power, Resilience & Developer"), pal.text_primary);
        cv.draw_text(&fonts.sm, c.x + 24, c.y + 42, lang.pick("Arrêt système, noyau de secours ExoPhoenix et options développeur", "Power actions, ExoPhoenix backup kernel, and developer tools"), pal.text_secondary);

        // Power actions
        let pcard = Rect::new(c.x + 24, c.y + 74, c.w - 48, 74);
        cv.fill_rounded_rect(pcard, 12, pal.card_bg);
        cv.stroke_rounded_rect(pcard, 12, pal.border_subtle);
        cv.draw_text(&fonts.md, pcard.x + 14, pcard.y + 12, lang.pick("Actions d'alimentation", "Power controls"), pal.text_primary);
        let rb = Rect::new(pcard.x + 14, pcard.y + 38, 134, 28);
        let sd = Rect::new(rb.right() + 12, pcard.y + 38, 134, 28);
        let lk = Rect::new(sd.right() + 12, pcard.y + 38, 134, 28);
        draw_button(cv, rb, lang.pick("Redémarrer", "Reboot"), false, rb.contains(mx, my), pal, &fonts.sm);
        draw_button(cv, sd, lang.pick("Éteindre", "Shut down"), false, sd.contains(mx, my), pal, &fonts.sm);
        draw_button(cv, lk, lang.pick("Verrouiller", "Lock"), false, lk.contains(mx, my), pal, &fonts.sm);

        // ExoPhoenix status
        let phx = Rect::new(c.x + 24, c.y + 164, c.w - 48, 86);
        cv.fill_rounded_rect(phx, 12, pal.card_bg);
        cv.stroke_rounded_rect(phx, 12, pal.border_subtle);
        cv.draw_text(&fonts.md, phx.x + 14, phx.y + 12, "ExoPhoenix — Noyau de secours A/B", pal.text_primary);
        cv.draw_text(&fonts.sm, phx.x + 14, phx.y + 36, &t.last_phoenix_msg, pal.text_secondary);
        cv.draw_text(&fonts.sm, phx.x + 14, phx.y + 58, &format!("Dernier cycle : #{} • Temps bascule : {} µs", t.phoenix_rec.cycle_id, t.phoenix_rec.delta_sla_us), pal.text_muted);

        // Developer mode toggle (Spec §1.19)
        let dcard = Rect::new(c.x + 24, c.y + 266, c.w - 48, 60);
        cv.fill_rounded_rect(dcard, 12, pal.card_bg);
        cv.stroke_rounded_rect(dcard, 12, pal.border_subtle);
        cv.draw_text(&fonts.md, dcard.x + 14, dcard.y + 10, lang.pick("Mode Développeur", "Developer Mode"), pal.text_primary);
        cv.draw_text(&fonts.sm, dcard.x + 14, dcard.y + 32, lang.pick("Débloque les tests ExoPhoenix, l'overlay FPS et le banc complet", "Unlocks ExoPhoenix switch tests, FPS overlay, and full profiler"), pal.text_muted);
        draw_toggle(cv, Rect::new(dcard.right() - 68, dcard.y + 18, 50, 24), cfg.dev_mode, pal.accent, pal);

        if cfg.dev_mode {
            let dev_box = Rect::new(c.x + 24, c.y + 340, c.w - 48, 108);
            cv.fill_rounded_rect(dev_box, 12, pal.card_bg);
            cv.stroke_rounded_rect(dev_box, 12, pal.accent.with_alpha(0x88));
            cv.draw_text(&fonts.sm, dev_box.x + 14, dev_box.y + 12, "Outils Développeur (Actif)", pal.accent);
            cv.draw_text(&fonts.sm, dev_box.x + 14, dev_box.y + 34, &format!("Syscalls : {} (fast {}) • IPC : {} envoyés, {} perdus", t.dispatch_total, t.dispatch_fast, t.ipc_sent, t.ipc_dropped), pal.text_secondary);
            let test_btn = Rect::new(dev_box.x + 14, dev_box.y + 62, 224, 32);
            let bench_btn = Rect::new(test_btn.right() + 12, dev_box.y + 62, 200, 32);
            draw_button(cv, test_btn, lang.pick("Tester bascule ExoPhoenix", "Test ExoPhoenix switch"), true, test_btn.contains(mx, my), pal, &fonts.sm);
            draw_button(cv, bench_btn, lang.pick("Lancer ExoBench complet", "Run Full ExoBench"), false, bench_btn.contains(mx, my), pal, &fonts.sm);
        }
    }

    pub(crate) fn click_power_dev(&self, c: Rect, mx: i32, my: i32, _theme: &mut Theme, cfg: &mut SystemConfig) -> AppAction {
        let pcard = Rect::new(c.x + 24, c.y + 74, c.w - 48, 74);
        if Rect::new(pcard.x + 14, pcard.y + 38, 134, 28).contains(mx, my) { return AppAction::Reboot; }
        if Rect::new(pcard.x + 160, pcard.y + 38, 134, 28).contains(mx, my) { return AppAction::Shutdown; }
        if Rect::new(pcard.x + 306, pcard.y + 38, 134, 28).contains(mx, my) { return AppAction::LockScreen; }

        let dcard = Rect::new(c.x + 24, c.y + 266, c.w - 48, 60);
        if dcard.contains(mx, my) {
            cfg.dev_mode = !cfg.dev_mode;
            return AppAction::Redraw;
        }
        if cfg.dev_mode {
            let dev_box = Rect::new(c.x + 24, c.y + 340, c.w - 48, 108);
            if Rect::new(dev_box.x + 14, dev_box.y + 62, 224, 32).contains(mx, my) {
                // The kernel decides: it refuses on a system that is not made for tests.
                return AppAction::TriggerPhoenixSwitch;
            }
            if Rect::new(dev_box.x + 250, dev_box.y + 62, 200, 32).contains(mx, my) {
                return AppAction::RunBenchAll;
            }
        }
        AppAction::None
    }
}
