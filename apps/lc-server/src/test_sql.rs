//! Sonde SQL des tests : les requêtes envoyées par une base, et par elle seule.

#![allow(clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::ThreadId;

use tracing::dispatcher::Dispatch;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

/// Requêtes d'une seule connexion (celle du test qui les a attachées), dans
/// l'ordre d'exécution.
#[derive(Default)]
struct SqlLog(Mutex<Vec<String>>);

/// Répartition des événements `sqlx::query` par connexion.
///
/// sqlx-sqlite journalise chaque requête depuis le thread dédié de sa
/// connexion. `cargo test` lance tous les tests dans un seul processus :
/// un compteur global additionne donc le SQL des tests voisins (observé :
/// 55 « lookups » sur une page qui n'en fait aucun). Chaque test marque sa
/// connexion avec une requête jeton ; le thread qui la journalise est
/// alors rattaché au journal de ce test, et lui seul.
#[derive(Default)]
struct SqlProbeRegistry {
    pending: Mutex<HashMap<String, Arc<SqlLog>>>,
    by_thread: Mutex<HashMap<ThreadId, Arc<SqlLog>>>,
}

const SQL_PROBE_MARKER: &str = "lc_sql_probe_";
/// La requête du N+1 legacy (~2 fois par item), absente de la liste paginée.
const ASSET_LOOKUP_SQL: &str = "FROM media_assets WHERE id = ?";

struct SqlProbeLayer(Arc<SqlProbeRegistry>);

impl<S: tracing::Subscriber> Layer<S> for SqlProbeLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        // Pas de filtre de niveau : une requête lente (≥ 1 s sous charge)
        // est journalisée en WARN par sqlx et doit compter aussi.
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        /// `db.statement` porte le SQL complet, sauf quand il est assez court
        /// pour tenir dans `summary` : il est alors vide.
        #[derive(Default)]
        struct StatementVisitor {
            statement: String,
            summary: String,
        }
        impl StatementVisitor {
            fn push(&mut self, field: &tracing::field::Field, text: &str) {
                match field.name() {
                    "db.statement" => self.statement.push_str(text),
                    "summary" => self.summary.push_str(text),
                    _ => {}
                }
            }
            /// SQL complet, sur une ligne.
            fn sql(&self) -> String {
                let full = if self.statement.trim().is_empty() {
                    &self.summary
                } else {
                    &self.statement
                };
                full.split_whitespace().collect::<Vec<_>>().join(" ")
            }
        }
        impl tracing::field::Visit for StatementVisitor {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.push(field, value);
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.push(field, &format!("{value:?}"));
            }
        }
        let mut visitor = StatementVisitor::default();
        event.record(&mut visitor);
        let statement = visitor.sql();
        let thread = std::thread::current().id();

        if let Some(position) = statement.find(SQL_PROBE_MARKER) {
            let token: String = statement[position..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let log = self.0.pending.lock().expect("jetons SQL").remove(&token);
            if let Some(log) = log {
                self.0
                    .by_thread
                    .lock()
                    .expect("threads SQL")
                    .insert(thread, log);
            }
            return;
        }
        let log = self
            .0
            .by_thread
            .lock()
            .expect("threads SQL")
            .get(&thread)
            .cloned();
        if let Some(log) = log {
            log.0.lock().expect("journal SQL").push(statement);
        }
    }
}

/// Installé une seule fois avec un filtre DEBUG pour rendre les événements
/// sqlx visibles.
fn sql_probe_registry() -> Arc<SqlProbeRegistry> {
    static REGISTRY: OnceLock<Arc<SqlProbeRegistry>> = OnceLock::new();
    REGISTRY
        .get_or_init(|| {
            let registry = Arc::new(SqlProbeRegistry::default());
            let subscriber = tracing_subscriber::registry()
                .with(SqlProbeLayer(registry.clone()))
                .with(tracing_subscriber::filter::LevelFilter::DEBUG);
            tracing::dispatcher::set_global_default(Dispatch::new(subscriber))
                .expect("subscriber SQL global");
            registry
        })
        .clone()
}

/// Suit le SQL de l'unique connexion d'une base en mémoire
/// (`Db::open_in_memory` force une connexion, donc un seul thread).
pub(crate) struct SqlProbe(Arc<SqlLog>);

impl SqlProbe {
    pub(crate) async fn attach(db: &lc_db::Db) -> Self {
        assert_eq!(
            db.pool().options().get_max_connections(),
            1,
            "la sonde SQL suit une seule connexion"
        );
        let registry = sql_probe_registry();
        let log = Arc::new(SqlLog::default());
        let token = format!("{SQL_PROBE_MARKER}{}", uuid::Uuid::new_v4().simple());
        registry
            .pending
            .lock()
            .expect("jetons SQL")
            .insert(token.clone(), log.clone());
        sqlx::query(&format!("SELECT 1 AS {token} WHERE 1 = 1"))
            .execute(db.pool())
            .await
            .expect("requête jeton");
        assert!(
            !registry
                .pending
                .lock()
                .expect("jetons SQL")
                .contains_key(&token),
            "la requête jeton n'a pas été journalisée (instrumentation cassée)"
        );
        Self(log)
    }

    /// Oublie les requêtes vues jusqu'ici.
    pub(crate) fn reset(&self) {
        self.0 .0.lock().expect("journal SQL").clear();
    }

    /// Requêtes vues depuis le dernier [`Self::reset`], dans l'ordre.
    pub(crate) fn log(&self) -> Vec<String> {
        self.0 .0.lock().expect("journal SQL").clone()
    }

    pub(crate) fn asset_lookups(&self) -> usize {
        self.count_containing(ASSET_LOOKUP_SQL)
    }

    /// Nombre de requêtes dont le SQL contient `fragment`.
    pub(crate) fn count_containing(&self, fragment: &str) -> usize {
        self.log()
            .iter()
            .filter(|statement| statement.contains(fragment))
            .count()
    }

    pub(crate) fn statements(&self) -> usize {
        self.log().len()
    }
}
