//! Motor de recuperación multi-vista y multi-salto mediante Personalized PageRank (`petgraph`).

use std::collections::{HashMap, HashSet};

use corvus_core::{GraphView, MemoryNodeSummary, MemoryQuery, MemoryStatus, Result};
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;

use crate::store::{GraphNode, GraphStore};

/// Parámetros configurables del algoritmo Personalized PageRank (HippoRAG + Jev-Mem).
#[derive(Debug, Clone)]
pub struct RetrievalConfig {
    /// Máximo de nodos devueltos tras el ranking.
    pub max_nodes: usize,
    /// Factor de amortiguación (`d`) en `[0.0, 0.99]`.
    pub damping: f32,
    /// Número de iteraciones de propagación de potencia sobre el grafo.
    pub iterations: usize,
    /// Umbral mínimo de puntuación para **Adaptive Stopping**.
    pub min_score_threshold: f32,
    /// Ponderaciones específicas por vista (`Semantic`, `Temporal`, `Causal`, `Entity`).
    pub view_weights: HashMap<GraphView, f32>,
}

impl Default for RetrievalConfig {
    fn default() -> Self {
        let mut view_weights = HashMap::new();
        view_weights.insert(GraphView::Semantic, 1.0);
        view_weights.insert(GraphView::Temporal, 1.0);
        view_weights.insert(GraphView::Causal, 1.0);
        view_weights.insert(GraphView::Entity, 1.0);

        Self {
            max_nodes: 6,
            damping: 0.85,
            iterations: 15,
            min_score_threshold: 0.01,
            view_weights,
        }
    }
}

/// Recupera memorias relevantes combinando FTS5, coincidencia léxica, vistas Jev-Mem y PPR multi-salto.
///
/// Garantiza el aislamiento en 2 capas: únicamente carga nodos `Active` (`valid_to IS NULL`)
/// del `project_id` consultado (y `Global` si `query.include_global` es `true`), nunca de otros
/// proyectos, junto con las aristas vigentes entre esos nodos visibles.
pub fn retrieve_ppr(
    store: &GraphStore,
    query: &MemoryQuery,
    config: &RetrievalConfig,
) -> Result<Vec<MemoryNodeSummary>> {
    let limit = if query.max_nodes == 0 {
        config.max_nodes
    } else {
        config.max_nodes.min(query.max_nodes)
    };
    if limit == 0 {
        return Ok(Vec::new());
    }

    let nodes: Vec<GraphNode> = store
        .list_nodes_visible_to(query.project_id, query.include_global, true)?
        .into_iter()
        .filter(|n| n.status == MemoryStatus::Active && n.valid_to.is_none())
        .collect();

    if nodes.is_empty() {
        return Ok(Vec::new());
    }

    // 1. Construye el grafo dirigido en memoria solo con los nodos visibles vigentes.
    let mut graph: DiGraph<String, (f32, GraphView)> =
        DiGraph::with_capacity(nodes.len(), nodes.len() * 2);
    let mut id_to_idx: HashMap<String, NodeIndex> = HashMap::with_capacity(nodes.len());

    for node in &nodes {
        let idx = graph.add_node(node.id.clone());
        id_to_idx.insert(node.id.clone(), idx);
    }

    let active_edges = store.list_edges(true)?;
    for edge in active_edges {
        if let (Some(&from_idx), Some(&to_idx)) =
            (id_to_idx.get(&edge.from_node), id_to_idx.get(&edge.to_node))
        {
            if from_idx == to_idx {
                continue;
            }
            let base_weight = edge.weight.max(0.01);
            graph.add_edge(from_idx, to_idx, (base_weight, edge.view));
            // Arista inversa atenuada (0.55) para permitir propagación bidireccional en multi-salto.
            graph.add_edge(
                to_idx,
                from_idx,
                ((base_weight * 0.55).max(0.01), edge.view),
            );
        }
    }

    // 2. Calcula el vector de personalización combinando FTS5, título/tags, vista, confianza y edición humana.
    let personalization = build_personalization(store, query, config, &nodes)?;
    let Some(p) = personalization else {
        return Ok(Vec::new());
    };

    // 3. Ejecuta Personalized PageRank ponderado por peso de arista y vista.
    let ppr_scores = run_ppr(&graph, &p, query, config);

    // 4. Combina propagación PPR con anclaje directo en la semilla para evitar que nodos puente
    //    de mayor grado desplacen al nodo con coincidencia léxica exacta, y aplica Adaptive Stopping.
    let mut ranked: Vec<(usize, f32)> = ppr_scores
        .into_iter()
        .enumerate()
        .map(|(idx, ppr)| (idx, 0.65 * ppr + 0.35 * p[idx]))
        .filter(|&(_, score)| score > 0.0)
        .collect();

    ranked.sort_by(|&(idx_a, score_a), &(idx_b, score_b)| {
        score_b
            .total_cmp(&score_a)
            .then_with(|| nodes[idx_b].updated_at.cmp(&nodes[idx_a].updated_at))
            .then_with(|| nodes[idx_a].id.cmp(&nodes[idx_b].id))
    });

    if ranked.is_empty() {
        return Ok(Vec::new());
    }

    let mut selected: Vec<MemoryNodeSummary> = ranked
        .iter()
        .copied()
        .filter(|&(_, score)| score >= config.min_score_threshold)
        .take(limit)
        .map(|(idx, score)| nodes[idx].to_summary(score))
        .collect();

    // Adaptive Stopping: conserva al menos el mejor candidato si supera 0 y hubo coincidencia.
    if selected.is_empty() {
        let (best_idx, best_score) = ranked[0];
        if best_score > 0.0 {
            selected.push(nodes[best_idx].to_summary(best_score));
        }
    }

    Ok(selected)
}

fn build_personalization(
    store: &GraphStore,
    query: &MemoryQuery,
    config: &RetrievalConfig,
    nodes: &[GraphNode],
) -> Result<Option<Vec<f32>>> {
    let query_tokens = tokenize_set(&query.query);
    let fts_hits = store.search_fts(
        &query.query,
        query.project_id,
        query.include_global,
        nodes.len().max(32),
    )?;

    let mut fts_map: HashMap<String, f32> = HashMap::with_capacity(fts_hits.len());
    let mut max_fts = 0.0_f32;
    for (id, score) in fts_hits {
        if score > max_fts {
            max_fts = score;
        }
        fts_map.insert(id, score);
    }

    let mut raw = vec![0.0_f32; nodes.len()];
    let empty_text_query = query_tokens.is_empty();

    for (i, node) in nodes.iter().enumerate() {
        let base_relevance = if empty_text_query {
            if !query.views.is_empty() && query.views.contains(&node.view) {
                1.0
            } else {
                0.0
            }
        } else {
            let fts_norm = if max_fts > 0.0 {
                fts_map.get(&node.id).copied().unwrap_or(0.0) / max_fts
            } else {
                0.0
            };

            let title_tokens = tokenize_set(&node.title);
            let tag_tokens: HashSet<String> =
                node.tags.iter().flat_map(|t| tokenize_set(t)).collect();
            let summary_tokens = tokenize_set(&node.short_summary);

            let title_overlap = overlap_ratio(&query_tokens, &title_tokens);
            let tag_overlap = overlap_ratio(&query_tokens, &tag_tokens);
            let summary_overlap = overlap_ratio(&query_tokens, &summary_tokens);

            fts_norm * 0.65 + title_overlap * 0.45 + tag_overlap * 0.35 + summary_overlap * 0.20
        };

        if base_relevance <= 0.0 {
            continue;
        }

        let query_view_boost = if query.views.is_empty() {
            1.0
        } else if query.views.contains(&node.view) {
            1.35
        } else {
            0.85
        };
        let config_view_weight = config
            .view_weights
            .get(&node.view)
            .copied()
            .unwrap_or(1.0)
            .max(0.05);
        let confidence_factor = 0.5 + 0.5 * node.confidence.clamp(0.0, 1.0);
        let human_boost = if node.human_edited { 1.20 } else { 1.0 };

        raw[i] = base_relevance
            * query_view_boost
            * config_view_weight
            * confidence_factor
            * human_boost;
    }

    let total: f32 = raw.iter().sum();
    if total <= 0.0 {
        return Ok(None);
    }

    for v in &mut raw {
        *v /= total;
    }

    Ok(Some(raw))
}

fn run_ppr(
    graph: &DiGraph<String, (f32, GraphView)>,
    personalization: &[f32],
    query: &MemoryQuery,
    config: &RetrievalConfig,
) -> Vec<f32> {
    let n = graph.node_count();
    let damping = config.damping.clamp(0.0, 0.99);
    let iterations = config.iterations.max(1);

    // Precomputa las adyacencias ponderadas para acelerar las iteraciones de PPR.
    let mut adj: Vec<Vec<(usize, f32)>> = vec![Vec::new(); n];
    let mut out_sums: Vec<f32> = vec![0.0; n];

    for u in 0..n {
        let u_idx = NodeIndex::new(u);
        let mut total_w = 0.0_f32;
        let mut edges_u = Vec::new();

        for edge_ref in graph.edges(u_idx) {
            let v = edge_ref.target().index();
            let &(raw_w, edge_view) = edge_ref.weight();
            let cfg_w = config
                .view_weights
                .get(&edge_view)
                .copied()
                .unwrap_or(1.0)
                .max(0.01);
            let query_view_w = if query.views.is_empty() {
                1.0
            } else if query.views.contains(&edge_view) {
                1.25
            } else {
                0.85
            };
            let eff_w = raw_w * cfg_w * query_view_w;
            total_w += eff_w;
            edges_u.push((v, eff_w));
        }

        out_sums[u] = total_w;
        adj[u] = edges_u;
    }

    let mut rank = personalization.to_vec();

    for _ in 0..iterations {
        let mut next: Vec<f32> = personalization
            .iter()
            .map(|&p| (1.0 - damping) * p)
            .collect();

        let mut dangling_mass = 0.0_f32;
        for u in 0..n {
            if out_sums[u] <= 0.0 {
                dangling_mass += rank[u];
            } else {
                let share = damping * rank[u] / out_sums[u];
                for &(v, w) in &adj[u] {
                    next[v] += share * w;
                }
            }
        }

        if dangling_mass > 0.0 {
            for (v, &p) in personalization.iter().enumerate() {
                next[v] += damping * dangling_mass * p;
            }
        }

        rank = next;
    }

    rank
}

fn tokenize_set(text: &str) -> HashSet<String> {
    let mut tokens = HashSet::new();
    let mut current = String::new();

    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            tokens.insert(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.insert(current);
    }

    tokens
}

fn overlap_ratio(query_tokens: &HashSet<String>, doc_tokens: &HashSet<String>) -> f32 {
    if query_tokens.is_empty() || doc_tokens.is_empty() {
        return 0.0;
    }
    let matches = query_tokens
        .iter()
        .filter(|t| doc_tokens.contains(*t))
        .count();
    matches as f32 / query_tokens.len() as f32
}
