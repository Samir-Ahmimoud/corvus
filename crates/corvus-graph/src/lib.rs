//! Context Graph Temporal embebido (`Jev-Mem` + A-MEM + PPR) con bóveda Markdown Obsidian.

pub mod evolution;
pub mod graph;
pub mod obsidian;
pub mod sanitizer;
pub mod store;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use corvus_core::{
    CorvusError, GraphStats, GraphView, InboxProposal, InboxProposalStatus, MemoryGraph,
    MemoryNodeSummary, MemoryQuery, ProjectId, Result, SessionId, VaultSyncReport,
};

pub use evolution::{
    NewNodeInput, add_node_with_evolution, decide_proposal, evolve_links, ingest_episode,
    record_correction,
};
pub use graph::{RetrievalConfig, retrieve_ppr};
pub use obsidian::{export_to_vault, sync_vault};
pub use sanitizer::{SanitizationReport, sanitize_for_global};
pub use store::{GraphEdge, GraphNode, GraphStore, VaultFileState};

/// Fachada de alto nivel para el Context Graph Temporal con bóveda Markdown Obsidian y aislamiento en 2 capas.
#[derive(Debug, Clone)]
pub struct ContextGraph {
    store: GraphStore,
    vault_root: PathBuf,
}

impl ContextGraph {
    /// Abre o inicializa el grafo temporal sobre disco (`db_path`) y su bóveda Obsidian (`vault_root`).
    pub fn open(db_path: impl AsRef<Path>, vault_root: impl AsRef<Path>) -> Result<Self> {
        let store = GraphStore::open(db_path.as_ref())?;
        Ok(Self {
            store,
            vault_root: vault_root.as_ref().to_path_buf(),
        })
    }

    /// Inicializa un grafo efímero en memoria RAM vinculado a la bóveda `vault_root`.
    pub fn open_in_memory(vault_root: impl AsRef<Path>) -> Result<Self> {
        let store = GraphStore::open_in_memory()?;
        Ok(Self {
            store,
            vault_root: vault_root.as_ref().to_path_buf(),
        })
    }

    /// Devuelve una referencia al almacén SQLite subyacente.
    #[must_use]
    pub fn store(&self) -> &GraphStore {
        &self.store
    }

    /// Devuelve la ruta raíz de la bóveda Markdown Obsidian.
    #[must_use]
    pub fn vault_root(&self) -> &Path {
        &self.vault_root
    }

    /// Inserta un nuevo nodo activo y ejecuta la evolución automática de enlaces A-MEM en su mismo ámbito.
    pub fn add_node(&self, input: NewNodeInput) -> Result<GraphNode> {
        evolution::add_node_with_evolution(&self.store, input)
    }

    /// Invalida temporalmente un nodo antiguo creando su reemplazo causal `Invalidates`.
    pub fn record_correction(
        &self,
        project_id: ProjectId,
        target_node_id: &str,
        new_title: &str,
        new_summary: &str,
        new_body: &str,
        reason: &str,
    ) -> Result<(GraphNode, String)> {
        evolution::record_correction(
            &self.store,
            project_id,
            target_node_id,
            new_title,
            new_summary,
            new_body,
            reason,
        )
    }

    /// Registra un episodio en memoria local del proyecto y crea propuesta sanitizada en Inbox si aplica.
    pub fn ingest_episode(
        &self,
        session_id: SessionId,
        project_id: ProjectId,
        repo_path: &Path,
        prompt: &str,
        response: &str,
        files_changed: usize,
    ) -> Result<(GraphNode, Option<InboxProposal>)> {
        evolution::ingest_episode(
            &self.store,
            session_id,
            project_id,
            repo_path,
            prompt,
            response,
            files_changed,
        )
    }

    /// Recupera memorias relevantes mediante PPR filtrando por vistas `Jev-Mem`, límite y alcance global.
    pub fn retrieve_with_views(
        &self,
        project_id: ProjectId,
        query: &str,
        views: Vec<GraphView>,
        max_nodes: usize,
        include_global: bool,
    ) -> Result<Vec<MemoryNodeSummary>> {
        let effective_max = if max_nodes == 0 {
            RetrievalConfig::default().max_nodes
        } else {
            max_nodes
        };
        let memory_query = MemoryQuery {
            project_id,
            query: query.to_string(),
            views,
            max_nodes: effective_max,
            include_global,
        };
        let config = RetrievalConfig {
            max_nodes: effective_max,
            ..RetrievalConfig::default()
        };
        graph::retrieve_ppr(&self.store, &memory_query, &config)
    }

    /// Recupera memorias relevantes usando una consulta estructurada y configuración PPR explícita.
    pub fn retrieve_with_config(
        &self,
        query: &MemoryQuery,
        config: &RetrievalConfig,
    ) -> Result<Vec<MemoryNodeSummary>> {
        graph::retrieve_ppr(&self.store, query, config)
    }

    /// Lista las propuestas del Inbox filtradas opcionalmente por estado.
    pub fn list_inbox(&self, status: Option<InboxProposalStatus>) -> Result<Vec<InboxProposal>> {
        self.store.list_proposals(status)
    }

    /// Actualiza la recomendación y confianza calibrada de una propuesta (p. ej. tras System-One).
    pub fn update_proposal_triage(
        &self,
        proposal_id: &str,
        recommended_action: &str,
        confidence: f32,
    ) -> Result<()> {
        self.store
            .update_proposal_triage(proposal_id, recommended_action, confidence)
    }

    /// Aprueba o rechaza una propuesta del Inbox; al aprobarla promueve el patrón sanitizado a `Global`.
    pub fn decide_inbox_proposal(
        &self,
        proposal_id: &str,
        approve: bool,
        note: Option<&str>,
    ) -> Result<(InboxProposal, Option<GraphNode>)> {
        evolution::decide_proposal(&self.store, proposal_id, approve, note)
    }

    /// Sincroniza bidireccionalmente la bóveda Obsidian en disco con SQLite.
    pub fn sync_vault(&self) -> Result<VaultSyncReport> {
        obsidian::sync_vault(&self.store, &self.vault_root)
    }

    /// Calcula estadísticas del Context Graph (aisladas si se especifica `project_id`).
    pub fn stats(&self, project_id: Option<ProjectId>) -> Result<GraphStats> {
        self.store.stats(project_id, &self.vault_root)
    }
}

#[async_trait]
impl MemoryGraph for ContextGraph {
    async fn retrieve(&self, query: MemoryQuery) -> Result<Vec<MemoryNodeSummary>> {
        let store = self.store.clone();
        let max_nodes = if query.max_nodes == 0 {
            RetrievalConfig::default().max_nodes
        } else {
            query.max_nodes
        };
        let config = RetrievalConfig {
            max_nodes,
            ..RetrievalConfig::default()
        };
        tokio::task::spawn_blocking(move || graph::retrieve_ppr(&store, &query, &config))
            .await
            .map_err(|e| {
                CorvusError::Storage(format!(
                    "Error ejecutando recuperación PPR en hilo bloqueante: {e}"
                ))
            })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use corvus_core::{EdgeRelation, MemoryLayer, MemoryScope, MemoryStatus};
    use tempfile::TempDir;
    use uuid::Uuid;

    fn sample_input(
        scope: MemoryScope,
        view: GraphView,
        layer: MemoryLayer,
        title: &str,
        summary: &str,
        body: &str,
        tags: &[&str],
    ) -> NewNodeInput {
        NewNodeInput {
            scope,
            view,
            layer,
            title: title.to_string(),
            short_summary: summary.to_string(),
            body: body.to_string(),
            tags: tags.iter().map(|s| (*s).to_string()).collect(),
            confidence: 0.9,
            source_session_id: None,
        }
    }

    #[test]
    fn sanitizer_redacts_paths_secrets_emails_ips_and_terms() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let repo_path = tmp.path().join("acme-secret-repo");
        std::fs::create_dir_all(&repo_path).expect("debe crear repo dir");
        let canonical_repo = std::fs::canonicalize(&repo_path).expect("debe canonicalizar");

        let input = format!(
            "En {} y {} y /home/alice_dev/work/app/main.rs y /Users/bob/Code/lib.rs: \
             usa CORVUS_SECRET_GITHUB99, sk-1234567890abcdef, ghp_abcdef1234567890, \
             AKIAIOSFODNN7EXAMPLE, Bearer eyJhbGciOiJIUzI1NiJ9.payload, \
             OPENAI_API_KEY=supersecret123, TOKEN=tok_9988, SECRET=\"s3cr3t\", PASSWORD='pw123'. \
             Contacto dev@acme-corp.io en 10.20.30.40, 192.168.1.50, 172.16.5.9 (no 8.8.8.8 ni 172.32.0.1). \
             Cliente ProyectoFenix.",
            repo_path.display(),
            canonical_repo.display()
        );

        let report = sanitize_for_global(&input, Some(&repo_path), &["ProyectoFenix"]);
        assert!(report.redactions >= 14);
        assert_eq!(report.redactions, report.findings.len());
        assert!(
            !report
                .sanitized_text
                .contains(&repo_path.to_string_lossy().to_string())
        );
        assert!(!report.sanitized_text.contains("/home/alice_dev"));
        assert!(!report.sanitized_text.contains("/Users/bob"));
        assert!(!report.sanitized_text.contains("CORVUS_SECRET_GITHUB99"));
        assert!(!report.sanitized_text.contains("sk-1234567890abcdef"));
        assert!(!report.sanitized_text.contains("ghp_abcdef1234567890"));
        assert!(!report.sanitized_text.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!report.sanitized_text.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!report.sanitized_text.contains("supersecret123"));
        assert!(!report.sanitized_text.contains("tok_9988"));
        assert!(!report.sanitized_text.contains("s3cr3t"));
        assert!(!report.sanitized_text.contains("pw123"));
        assert!(!report.sanitized_text.contains("dev@acme-corp.io"));
        assert!(!report.sanitized_text.contains("10.20.30.40"));
        assert!(!report.sanitized_text.contains("192.168.1.50"));
        assert!(!report.sanitized_text.contains("172.16.5.9"));
        assert!(!report.sanitized_text.contains("ProyectoFenix"));

        // Preserva IPs públicas y rangos fuera de 172.16-31.x.x.
        assert!(report.sanitized_text.contains("8.8.8.8"));
        assert!(report.sanitized_text.contains("172.32.0.1"));
        assert!(report.sanitized_text.contains("[REDACTED_PATH]"));
        assert!(report.sanitized_text.contains("[REDACTED_SECRET]"));
        assert!(report.sanitized_text.contains("[REDACTED_EMAIL]"));
        assert!(report.sanitized_text.contains("[REDACTED_IP]"));
        assert!(report.sanitized_text.contains("[REDACTED_TERM]"));

        // Redacta también usuario extraído de ruta /home/<user> no genérico.
        let path_user_report = sanitize_for_global(
            "Autorizado para jdoe_eng en el build",
            Some(Path::new("/home/jdoe_eng/repos/app")),
            &[],
        );
        assert!(!path_user_report.sanitized_text.contains("jdoe_eng"));
        assert!(path_user_report.sanitized_text.contains("[REDACTED_PATH]"));
    }

    #[test]
    fn two_layer_isolation_prevents_cross_project_leaks() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let graph = ContextGraph::open_in_memory(tmp.path().join("vault")).expect("abre grafo");
        let proj_a = ProjectId::new();
        let proj_b = ProjectId::new();

        let node_a = graph
            .add_node(sample_input(
                MemoryScope::Project(proj_a),
                GraphView::Semantic,
                MemoryLayer::Semantic,
                "Migración PostgreSQL Alpha",
                "Usar sqlx con pool aislado en Alpha",
                "Detalles exclusivos del proyecto Alpha.",
                &["postgres", "alpha"],
            ))
            .expect("inserta A");

        let _node_b = graph
            .add_node(sample_input(
                MemoryScope::Project(proj_b),
                GraphView::Semantic,
                MemoryLayer::Semantic,
                "Migración PostgreSQL Beta",
                "Beta usa otro esquema secreto de PostgreSQL",
                "Detalles exclusivos del proyecto Beta.",
                &["postgres", "beta"],
            ))
            .expect("inserta B");

        let global_node = graph
            .add_node(sample_input(
                MemoryScope::Global,
                GraphView::Semantic,
                MemoryLayer::Procedural,
                "Buenas prácticas PostgreSQL",
                "Siempre validar migraciones en transacción",
                "Regla global reutilizable para PostgreSQL.",
                &["postgres", "sql"],
            ))
            .expect("inserta Global");

        // Proyecto A con include_global = true ve A y Global, NUNCA B.
        let hits_a_with_global = graph
            .retrieve_with_views(proj_a, "PostgreSQL migración", vec![], 10, true)
            .expect("consulta A con global");
        let ids_a: Vec<&str> = hits_a_with_global.iter().map(|n| n.id.as_str()).collect();
        assert!(ids_a.contains(&node_a.id.as_str()));
        assert!(ids_a.contains(&global_node.id.as_str()));
        assert_eq!(ids_a.len(), 2);

        // Proyecto A con include_global = false ve SOLO A.
        let hits_a_only = graph
            .retrieve_with_views(proj_a, "PostgreSQL", vec![], 10, false)
            .expect("consulta A sin global");
        assert_eq!(hits_a_only.len(), 1);
        assert_eq!(hits_a_only[0].id, node_a.id);

        // Proyecto B no puede corregir un nodo de Proyecto A.
        let err = graph
            .record_correction(
                proj_b,
                &node_a.id,
                "Intento indebido",
                "No permitido",
                "Cuerpo",
                "Intento cruzado",
            )
            .expect_err("debe denegar corrección entre proyectos");
        assert!(matches!(err, CorvusError::PolicyDenied(_)));

        // Las estadísticas filtradas por proyecto tampoco exponen nodos del otro proyecto.
        let stats_a = graph.stats(Some(proj_a)).expect("stats A");
        assert_eq!(stats_a.project_nodes, 1);
        assert_eq!(stats_a.global_nodes, 1);
        assert_eq!(stats_a.total_nodes, 2);
    }

    #[test]
    fn temporal_invalidation_supersedes_old_node_and_creates_causal_edge() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let graph = ContextGraph::open_in_memory(tmp.path().join("vault")).expect("abre grafo");
        let proj = ProjectId::new();

        let old_node = graph
            .add_node(sample_input(
                MemoryScope::Project(proj),
                GraphView::Semantic,
                MemoryLayer::Semantic,
                "Cliente HTTP bloqueante",
                "Usar reqwest::blocking para consultar APIs",
                "Patrón antiguo síncrono para peticiones HTTP.",
                &["http", "reqwest"],
            ))
            .expect("inserta antiguo");

        let (new_node, superseded_id) = graph
            .record_correction(
                proj,
                &old_node.id,
                "Cliente HTTP asíncrono con rustls",
                "Siempre usar reqwest asíncrono con rustls-tls en tokio",
                "Nunca bloquear el executor Tokio con reqwest::blocking.",
                "Evita bloqueos en runtime async",
            )
            .expect("registra corrección");

        assert_eq!(superseded_id, old_node.id);
        assert_eq!(new_node.confidence, 1.0);
        assert_eq!(new_node.status, MemoryStatus::Active);

        let old_reloaded = graph
            .store()
            .get_node(&old_node.id)
            .expect("lee antiguo")
            .expect("existe antiguo");
        assert_eq!(old_reloaded.status, MemoryStatus::Superseded);
        assert!(old_reloaded.valid_to.is_some());

        // Verifica arista causal `Invalidates`.
        let edges = graph
            .store()
            .list_edges_for_node(&new_node.id)
            .expect("lista aristas");
        assert!(edges.iter().any(|e| {
            e.from_node == new_node.id
                && e.to_node == old_node.id
                && e.relation == EdgeRelation::Invalidates
                && e.view == GraphView::Causal
        }));

        // La recuperación PPR solo devuelve el nodo vigente, nunca el Superseded.
        let hits = graph
            .retrieve_with_views(proj, "reqwest HTTP", vec![GraphView::Causal], 6, true)
            .expect("consulta PPR");
        assert!(hits.iter().any(|n| n.id == new_node.id));
        assert!(!hits.iter().any(|n| n.id == old_node.id));

        // Se propuso en Inbox para promoción sanitizada.
        let pending = graph
            .list_inbox(Some(InboxProposalStatus::Pending))
            .expect("lista inbox");
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].source_node_id.as_deref(),
            Some(new_node.id.as_str())
        );
    }

    #[test]
    fn ppr_multihop_retrieves_connected_nodes_without_direct_keyword_overlap() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let graph = ContextGraph::open_in_memory(tmp.path().join("vault")).expect("abre grafo");
        let proj = ProjectId::new();
        let now = Utc::now();

        // Nodo A (coincide con "deadlock"), Nodo B (sin la palabra deadlock), Nodo C (2 saltos), Nodo D (desconectado).
        let node_a = GraphNode {
            id: Uuid::new_v4().to_string(),
            scope: MemoryScope::Project(proj),
            view: GraphView::Causal,
            layer: MemoryLayer::Episodic,
            status: MemoryStatus::Active,
            title: "Deadlock en executor async".to_string(),
            short_summary: "Se produjo un deadlock al esperar tarea".to_string(),
            body: "El flujo quedó colgado por lock síncrono.".to_string(),
            tags: vec!["deadlock".to_string()],
            confidence: 0.9,
            valid_from: now,
            valid_to: None,
            created_at: now,
            updated_at: now,
            source_session_id: None,
            human_edited: false,
        };
        let node_b = GraphNode {
            id: Uuid::new_v4().to_string(),
            scope: MemoryScope::Project(proj),
            view: GraphView::Causal,
            layer: MemoryLayer::Semantic,
            status: MemoryStatus::Active,
            title: "Contención de Mutex estándar".to_string(),
            short_summary: "Mantener std::sync::Mutex cruzando await bloquea el hilo".to_string(),
            body: "Explicación intermedia del mecanismo de contención.".to_string(),
            tags: vec!["mutex".to_string()],
            confidence: 0.9,
            valid_from: now,
            valid_to: None,
            created_at: now,
            updated_at: now,
            source_session_id: None,
            human_edited: false,
        };
        let node_c = GraphNode {
            id: Uuid::new_v4().to_string(),
            scope: MemoryScope::Project(proj),
            view: GraphView::Causal,
            layer: MemoryLayer::Procedural,
            status: MemoryStatus::Active,
            title: "Regla tokio sync".to_string(),
            short_summary: "Reemplazar por canales mpsc o tokio::sync::RwLock".to_string(),
            body: "Solución arquitectónica a 2 saltos.".to_string(),
            tags: vec!["arquitectura".to_string()],
            confidence: 0.95,
            valid_from: now,
            valid_to: None,
            created_at: now,
            updated_at: now,
            source_session_id: None,
            human_edited: false,
        };
        let node_d = GraphNode {
            id: Uuid::new_v4().to_string(),
            scope: MemoryScope::Project(proj),
            view: GraphView::Entity,
            layer: MemoryLayer::Semantic,
            status: MemoryStatus::Active,
            title: "Paleta de colores CSS".to_string(),
            short_summary: "Tema oscuro con acentos azulados".to_string(),
            body: "Nada relacionado con concurrencia.".to_string(),
            tags: vec!["ui".to_string()],
            confidence: 0.9,
            valid_from: now,
            valid_to: None,
            created_at: now,
            updated_at: now,
            source_session_id: None,
            human_edited: false,
        };

        for n in [&node_a, &node_b, &node_c, &node_d] {
            graph.store().insert_node(n).expect("inserta nodo");
        }

        graph
            .store()
            .insert_edge(&GraphEdge {
                id: Uuid::new_v4().to_string(),
                from_node: node_a.id.clone(),
                to_node: node_b.id.clone(),
                relation: EdgeRelation::Causes,
                view: GraphView::Causal,
                weight: 1.0,
                valid_from: now,
                valid_to: None,
                reason: "A causado por B".to_string(),
                created_at: now,
            })
            .expect("arista A->B");
        graph
            .store()
            .insert_edge(&GraphEdge {
                id: Uuid::new_v4().to_string(),
                from_node: node_b.id.clone(),
                to_node: node_c.id.clone(),
                relation: EdgeRelation::RelatesTo,
                view: GraphView::Causal,
                weight: 1.0,
                valid_from: now,
                valid_to: None,
                reason: "B resuelto por C".to_string(),
                created_at: now,
            })
            .expect("arista B->C");

        let hits = graph
            .retrieve_with_views(proj, "deadlock", vec![GraphView::Causal], 6, false)
            .expect("recuperación PPR multi-salto");

        let hit_ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert!(hit_ids.contains(&node_a.id.as_str()));
        assert!(hit_ids.contains(&node_b.id.as_str()));
        assert!(hit_ids.contains(&node_c.id.as_str()));
        assert!(!hit_ids.contains(&node_d.id.as_str()));
        assert_eq!(hit_ids[0], node_a.id);
        assert!(hits[0].body.is_some());
    }

    #[test]
    fn amem_evolution_links_within_same_scope_up_to_four_without_duplicates() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let graph = ContextGraph::open_in_memory(tmp.path().join("vault")).expect("abre grafo");
        let proj = ProjectId::new();

        // Crea 5 nodos similares en el proyecto y 1 en Global con mismo tema.
        let mut proj_ids = Vec::new();
        for i in 0..5 {
            let n = graph
                .add_node(sample_input(
                    MemoryScope::Project(proj),
                    GraphView::Semantic,
                    MemoryLayer::Semantic,
                    &format!("Caché Redis sesión {i}"),
                    "Invalidación de caché Redis con TTL",
                    "Notas sobre Redis y claves TTL en el proyecto.",
                    &["redis", "cache"],
                ))
                .expect("inserta nodo proyecto");
            proj_ids.push(n.id);
        }

        let global_redis = graph
            .add_node(sample_input(
                MemoryScope::Global,
                GraphView::Semantic,
                MemoryLayer::Semantic,
                "Patrón global Redis",
                "Usar prefijos en claves Redis",
                "Regla global sobre Redis.",
                &["redis"],
            ))
            .expect("inserta nodo global");

        let target = graph
            .add_node(sample_input(
                MemoryScope::Project(proj),
                GraphView::Semantic,
                MemoryLayer::Semantic,
                "Compresión caché Redis",
                "Comprimir payloads grandes en caché Redis con TTL",
                "Nuevo nodo que debe enlazarse automáticamente.",
                &["redis", "cache"],
            ))
            .expect("inserta target");

        let target_edges = graph
            .store()
            .list_edges_for_node(&target.id)
            .expect("aristas del target");

        let outgoing_from_target: Vec<&GraphEdge> = target_edges
            .iter()
            .filter(|e| e.from_node == target.id)
            .collect();
        assert!((1..=4).contains(&outgoing_from_target.len()));
        assert!(
            outgoing_from_target
                .iter()
                .all(|e| e.to_node != global_redis.id),
            "evolve_links no debe mezclar nodos de distinto MemoryScope"
        );

        // Ejecutar evolve_links otra vez no debe duplicar aristas.
        let extra = evolve_links(graph.store(), &target).expect("re-evoluciona");
        assert_eq!(extra, 0);
    }

    #[test]
    fn obsidian_bidirectional_sync_imports_human_edits_and_avoids_global_leaks() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let vault = tmp.path().join("vault");
        let graph = ContextGraph::open_in_memory(&vault).expect("abre grafo");
        let proj = ProjectId::new();

        let n1 = graph
            .add_node(sample_input(
                MemoryScope::Global,
                GraphView::Semantic,
                MemoryLayer::Procedural,
                "Convención errores Rust",
                "Usar thiserror en librerías",
                "Cuerpo inicial sobre errores tipados.",
                &["rust", "errores"],
            ))
            .expect("inserta global 1");
        let n2 = graph
            .add_node(sample_input(
                MemoryScope::Global,
                GraphView::Semantic,
                MemoryLayer::Procedural,
                "Errores CLI Rust",
                "Usar anyhow en binarios Rust",
                "Complemento para binarios CLI.",
                &["rust", "errores"],
            ))
            .expect("inserta global 2");
        let proj_node = graph
            .add_node(sample_input(
                MemoryScope::Project(proj),
                GraphView::Temporal,
                MemoryLayer::Episodic,
                "Incidente secreto proyecto interno",
                "Detalle privado del proyecto",
                "Cuerpo privado.",
                &["interno"],
            ))
            .expect("inserta proyecto");

        // Añadimos también una arista Global -> Proyecto para verificar que global/*.md no filtre título privado.
        graph
            .store()
            .insert_edge(&GraphEdge {
                id: Uuid::new_v4().to_string(),
                from_node: n1.id.clone(),
                to_node: proj_node.id.clone(),
                relation: EdgeRelation::DerivedFrom,
                view: GraphView::Semantic,
                weight: 0.9,
                valid_from: Utc::now(),
                valid_to: None,
                reason: "Origen de prueba".to_string(),
                created_at: Utc::now(),
            })
            .expect("inserta arista");

        let first_sync = graph.sync_vault().expect("primera sincronización");
        assert_eq!(first_sync.exported_files, 3);
        assert_eq!(first_sync.imported_updates, 0);

        let states = graph
            .store()
            .list_vault_states()
            .expect("lista vault_file_state");
        let n1_state = states
            .iter()
            .find(|s| s.node_id == n1.id)
            .expect("debe existir estado para n1");
        let n1_path = vault.join(&n1_state.file_path);
        let original_md = std::fs::read_to_string(&n1_path).expect("lee markdown exportado");
        assert!(original_md.contains("## Relaciones"));
        assert!(original_md.contains(&n2.title));
        assert!(!original_md.contains("Incidente secreto proyecto interno"));

        // Simulamos edición humana en Obsidian (cambia título H1, short_summary, tags y cuerpo).
        let edited_md = original_md
            .replace(
                "short_summary: \"Usar thiserror en librerías\"",
                "short_summary: \"Resumen editado en Obsidian\"",
            )
            .replace("  - \"errores\"", "  - \"obsidian\"")
            .replace("# Convención errores Rust", "# Convención errores Rust (Revisada)")
            .replace(
                "Cuerpo inicial sobre errores tipados.",
                "Cuerpo ampliado manualmente desde Obsidian.\n\n## Subsección interna\nDetalle extra.",
            );
        std::fs::write(&n1_path, edited_md.as_bytes()).expect("escribe edición humana");

        let second_sync = graph.sync_vault().expect("segunda sincronización");
        assert_eq!(second_sync.imported_updates, 1);
        assert_eq!(second_sync.exported_files, 3);

        let updated = graph
            .store()
            .get_node(&n1.id)
            .expect("consulta nodo editado")
            .expect("existe nodo");
        assert!(updated.human_edited);
        assert_eq!(updated.confidence, 1.0);
        assert_eq!(updated.title, "Convención errores Rust (Revisada)");
        assert_eq!(updated.short_summary, "Resumen editado en Obsidian");
        assert!(updated.tags.contains(&"obsidian".to_string()));
        assert!(updated.body.contains("Detalle extra."));

        // Tercera sincronización sin cambios debe tener 0 importaciones.
        let third_sync = graph.sync_vault().expect("tercera sincronización");
        assert_eq!(third_sync.imported_updates, 0);
    }

    #[test]
    fn ingest_episode_and_inbox_approval_promote_sanitized_global_memory() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let repo = tmp.path().join("cliente-privado");
        std::fs::create_dir_all(&repo).expect("crea repo");

        let graph = ContextGraph::open_in_memory(tmp.path().join("vault")).expect("abre grafo");
        let proj_a = ProjectId::new();
        let proj_b = ProjectId::new();
        let session = SessionId::new();

        // Episodio normal sin marcadores: crea nodo Level 1 pero no propuesta Inbox.
        let (ep_plain, prop_plain) = graph
            .ingest_episode(
                session,
                proj_a,
                &repo,
                "Lista los módulos de crates/corvus-core",
                "Se revisaron types.rs y traits.rs.",
                0,
            )
            .expect("ingesta episodio normal");
        assert_eq!(ep_plain.layer, MemoryLayer::Episodic);
        assert_eq!(ep_plain.view, GraphView::Temporal);
        assert_eq!(ep_plain.scope, MemoryScope::Project(proj_a));
        assert!(prop_plain.is_none());

        // Episodio con marcador "siempre" + datos sensibles: crea propuesta sanitizada en Inbox.
        let prompt = format!(
            "Recuerda que siempre debemos correr cargo clippy en {} sin subir API_KEY=secret_xyz99 ni contactar dev@cliente.com ni usar 192.168.10.4",
            repo.display()
        );
        let (ep_rule, prop_opt) = graph
            .ingest_episode(
                session,
                proj_a,
                &repo,
                &prompt,
                "Entendido, ejecutado en /home/sami/work/app sin errores.",
                2,
            )
            .expect("ingesta episodio con regla");

        let proposal = prop_opt.expect("debe generar propuesta en Inbox");
        assert_eq!(proposal.status, InboxProposalStatus::Pending);
        assert!(!proposal.sanitized_summary.contains("secret_xyz99"));
        assert!(!proposal.sanitized_summary.contains("dev@cliente.com"));
        assert!(!proposal.sanitized_summary.contains("192.168.10.4"));
        assert!(
            !proposal
                .sanitized_summary
                .contains(&repo.to_string_lossy().to_string())
        );
        assert!(!proposal.sanitized_body.contains("/home/sami"));

        // Actualización de triaje System-One.
        graph
            .update_proposal_triage(&proposal.id, "auto_approve_recommended", 0.92)
            .expect("actualiza triaje");

        // Aprobación humana promueve a Global con arista DerivedFrom al episodio origen.
        let (decided, promoted_opt) = graph
            .decide_inbox_proposal(&proposal.id, true, Some("Buena regla global"))
            .expect("aprueba propuesta");
        assert_eq!(decided.status, InboxProposalStatus::Approved);
        assert_eq!(decided.recommended_action, "auto_approve_recommended");
        let promoted = promoted_opt.expect("debe crear nodo global");
        assert_eq!(promoted.scope, MemoryScope::Global);
        assert_eq!(promoted.status, MemoryStatus::Active);

        let edges = graph
            .store()
            .list_edges_for_node(&promoted.id)
            .expect("aristas del nodo promovido");
        assert!(edges.iter().any(|e| {
            e.from_node == promoted.id
                && e.to_node == ep_rule.id
                && e.relation == EdgeRelation::DerivedFrom
        }));

        // Otro proyecto B ahora ve la regla Global, pero no los episodios privados de A.
        let hits_b = graph
            .retrieve_with_views(proj_b, "cargo clippy", vec![], 6, true)
            .expect("proyecto B consulta global");
        assert!(hits_b.iter().any(|n| n.id == promoted.id));
        assert!(!hits_b.iter().any(|n| n.id == ep_rule.id));
    }

    #[test]
    fn fts_sanitizes_special_syntax_and_empty_queries_safely() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let graph = ContextGraph::open_in_memory(tmp.path().join("vault")).expect("abre grafo");
        let proj = ProjectId::new();

        graph
            .add_node(sample_input(
                MemoryScope::Project(proj),
                GraphView::Semantic,
                MemoryLayer::Semantic,
                "Errores de borrow checker en tokio::sync::Mutex",
                "Manejo seguro de referencias en futures",
                "Evitar guardar MutexGuard en puntos await.",
                &["borrow-checker", "tokio"],
            ))
            .expect("inserta nodo");

        // Consultas con operadores FTS5, comillas, asteriscos o solo símbolos no deben fallar.
        let tricky = graph
            .retrieve_with_views(
                proj,
                "NOT \"borrow\" OR (tokio::sync::Mutex*) AND ??? NEAR/2",
                vec![],
                5,
                true,
            )
            .expect("consulta con símbolos especiales no debe fallar");
        assert_eq!(tricky.len(), 1);

        let punctuation_only = graph
            .retrieve_with_views(proj, "??? --- *** \"\" ()", vec![], 5, true)
            .expect("consulta solo símbolos no debe fallar");
        assert!(punctuation_only.is_empty());

        let empty = graph
            .retrieve_with_views(proj, "   ", vec![], 5, true)
            .expect("consulta vacía no debe fallar");
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn memory_graph_trait_and_disk_persistence_work_across_reopen() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let db_path = tmp.path().join("data/graph.db");
        let vault_path = tmp.path().join("vault");
        let proj = ProjectId::new();

        let created_id = {
            let graph = ContextGraph::open(&db_path, &vault_path).expect("abre en disco");
            let node = graph
                .add_node(sample_input(
                    MemoryScope::Project(proj),
                    GraphView::Entity,
                    MemoryLayer::Semantic,
                    "Esquema WAL en rusqlite",
                    "Activar journal_mode=WAL y busy_timeout",
                    "Persistencia duradera para sesiones locales.",
                    &["sqlite", "wal"],
                ))
                .expect("inserta nodo");
            let report = graph.sync_vault().expect("exporta bóveda");
            assert_eq!(report.exported_files, 1);
            node.id
        };

        let reopened = ContextGraph::open(&db_path, &vault_path).expect("reabre en disco");
        let hits = reopened
            .retrieve(MemoryQuery {
                project_id: proj,
                query: "rusqlite WAL".to_string(),
                views: vec![GraphView::Entity],
                max_nodes: 4,
                include_global: true,
            })
            .await
            .expect("consulta async via MemoryGraph");

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, created_id);
        assert_eq!(reopened.stats(Some(proj)).expect("stats").total_nodes, 1);
    }

    #[test]
    fn adaptive_stopping_keeps_best_match_and_respects_view_weights() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let graph = ContextGraph::open_in_memory(tmp.path().join("vault")).expect("abre grafo");
        let proj = ProjectId::new();

        let causal = graph
            .add_node(sample_input(
                MemoryScope::Project(proj),
                GraphView::Causal,
                MemoryLayer::Semantic,
                "Fallo TLS certificado",
                "Diagnóstico de fallo TLS",
                "Explicación causal del fallo TLS.",
                &["tls"],
            ))
            .expect("inserta causal");

        let _temporal = graph
            .add_node(sample_input(
                MemoryScope::Project(proj),
                GraphView::Temporal,
                MemoryLayer::Episodic,
                "Fallo TLS certificado ayer",
                "Registro temporal de fallo TLS",
                "Evento temporal de fallo TLS.",
                &["tls"],
            ))
            .expect("inserta temporal");

        let mut cfg = RetrievalConfig {
            min_score_threshold: 0.99,
            max_nodes: 4,
            ..RetrievalConfig::default()
        };
        cfg.view_weights.insert(GraphView::Causal, 3.0);

        let hits = graph
            .retrieve_with_config(
                &MemoryQuery {
                    project_id: proj,
                    query: "Fallo TLS certificado".to_string(),
                    views: vec![GraphView::Causal],
                    max_nodes: 4,
                    include_global: false,
                },
                &cfg,
            )
            .expect("recupera con adaptive stopping");

        // Aunque el umbral sea 0.99, conserva al menos el mejor candidato si supera 0.
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, causal.id);
    }

    #[test]
    fn inbox_rejection_and_obsidian_status_edit_work_correctly() {
        let tmp = TempDir::new().expect("debe crear tempdir");
        let repo = tmp.path().join("mi-repo");
        std::fs::create_dir_all(&repo).expect("crea repo");
        let vault = tmp.path().join("vault");
        let graph = ContextGraph::open_in_memory(&vault).expect("abre grafo");
        let proj = ProjectId::new();

        let (_ep, prop_opt) = graph
            .ingest_episode(
                SessionId::new(),
                proj,
                &repo,
                "Prefiero usar tabulaciones de 2 espacios en este experimento temporal",
                "Aplicado.",
                1,
            )
            .expect("ingesta episodio");
        let prop = prop_opt.expect("genera propuesta");

        let (rejected, promoted) = graph
            .decide_inbox_proposal(&prop.id, false, Some("Demasiado específico"))
            .expect("rechaza propuesta");
        assert_eq!(rejected.status, InboxProposalStatus::Rejected);
        assert!(rejected.rationale.contains("Demasiado específico"));
        assert!(promoted.is_none());
        assert_eq!(graph.stats(Some(proj)).expect("stats").global_nodes, 0);

        // Exporta y marca el nodo del proyecto como `superseded` desde Obsidian.
        let n = graph
            .add_node(sample_input(
                MemoryScope::Project(proj),
                GraphView::Semantic,
                MemoryLayer::Semantic,
                "Nota editable de estado",
                "Resumen",
                "Contenido inicial.",
                &["test"],
            ))
            .expect("inserta nodo");
        graph.sync_vault().expect("exporta");

        let st = graph
            .store()
            .list_vault_states()
            .expect("estados")
            .into_iter()
            .find(|s| s.node_id == n.id)
            .expect("estado del nodo");
        let md_path = vault.join(&st.file_path);
        let raw = std::fs::read_to_string(&md_path).expect("lee md");
        std::fs::write(md_path, raw.replace("status: active", "status: superseded"))
            .expect("actualiza status en disco");

        let sync = graph.sync_vault().expect("re-sincroniza");
        assert_eq!(sync.imported_updates, 1);

        let reloaded = graph.store().get_node(&n.id).expect("lee").expect("existe");
        assert_eq!(reloaded.status, MemoryStatus::Superseded);
        assert!(reloaded.valid_to.is_some());
        assert!(reloaded.human_edited);
    }
}
