// SPDX-License-Identifier: MIT OR Apache-2.0
//! Clients gelés
//!
//! Un client dont le fil principal est bloqué (Thunar qui lit un partage
//! NFS chargé pendant une copie…) ne lit plus ses messages : les mouvements
//! du pointeur (jusqu'à 1000 par seconde avec une souris de jeu)
//! s'accumulent dans son socket, puis dans le tampon du compositeur, et
//! quand celui-ci est plein le client est déconnecté (il quitte alors sans
//! rien dire, GTK appelle `_exit`).
//!
//! Comme Mutter, le compositeur envoie un ping xdg au client sous le
//! pointeur ; sans réponse au bout de [`DELAI`], le client est gelé et ses
//! mouvements du pointeur sont suspendus (seule la dernière position
//! compte, elle lui est renvoyée à sa réponse). Les boutons et la molette
//! lui parviennent toujours : ils ne se remplacent pas les uns les autres.

use std::time::{Duration, Instant};

use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::shell::xdg::ShellClient;
use tracing::{info, warn};

/// Sans réponse au ping depuis ce délai, le client est gelé
pub const DELAI: Duration = Duration::from_secs(1);
/// Intervalle entre deux pings d'un client qui répond
pub const INTERVALLE: Duration = Duration::from_secs(1);

struct Suivi {
    client: ShellClient,
    /// Nom pour le journal (app_id)
    nom: String,
    /// Ping sans réponse, envoyé à cet instant
    ping: Option<Instant>,
    /// Dernière réponse
    pong: Option<Instant>,
    gele: bool,
}

#[derive(Default)]
pub struct Gel {
    suivis: Vec<Suivi>,
}

impl Gel {
    /// `true` si le client ne répond plus; lui envoie un ping s'il n'en a
    /// pas reçu depuis [`INTERVALLE`]
    pub fn verifier(&mut self, client: ShellClient, nom: impl FnOnce() -> String) -> bool {
        self.suivis.retain(|s| s.client.alive());
        let now = Instant::now();
        let i = match self.suivis.iter().position(|s| s.client == client) {
            Some(i) => i,
            None => {
                self.suivis.push(Suivi {
                    client,
                    nom: nom(),
                    ping: None,
                    pong: None,
                    gele: false,
                });
                self.suivis.len() - 1
            }
        };
        let s = &mut self.suivis[i];
        match s.ping {
            Some(t) => {
                if !s.gele && now - t >= DELAI {
                    s.gele = true;
                    warn!(
                        "client gelé: {} (pas de réponse depuis {DELAI:?}), mouvements du pointeur suspendus",
                        s.nom
                    );
                }
            }
            None => {
                if s.pong.is_none_or(|p| now - p >= INTERVALLE)
                    && s.client.send_ping(SERIAL_COUNTER.next_serial()).is_ok()
                {
                    s.ping = Some(now);
                }
            }
        }
        s.gele
    }

    /// Réponse au ping; `true` si le client était gelé
    pub fn pong(&mut self, client: &ShellClient) -> bool {
        let Some(s) = self.suivis.iter_mut().find(|s| s.client == *client) else {
            return false;
        };
        let now = Instant::now();
        let gele = s.gele;
        if gele && let Some(t) = s.ping {
            info!(
                "client {} de nouveau réactif après {:.1} s",
                s.nom,
                (now - t).as_secs_f64()
            );
        }
        s.ping = None;
        s.pong = Some(now);
        s.gele = false;
        gele
    }
}
