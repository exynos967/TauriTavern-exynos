//! Deterministic Personalized PageRank (PPR) associative recall over compiled entity/unit graphs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Directed weighted edge used as input to Personalized PageRank.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PprEdge {
    pub src: String,
    pub dst: String,
    pub weight: f32,
}

/// Hyperparameters controlling Personalized PageRank convergence and truncation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PprConfig {
    pub damping: f32,
    pub iterations: usize,
    pub top_k: usize,
}

impl Default for PprConfig {
    fn default() -> Self {
        Self {
            damping: 0.85,
            iterations: 20,
            top_k: 24,
        }
    }
}

const FORWARD_EDGE_MULTIPLIER: f64 = 1.0;
const REVERSE_EDGE_MULTIPLIER: f64 = 0.6;

/// Runs deterministic Personalized PageRank over a bidirectional sparse graph with slight
/// forward directional preference (`1.0x` forward, `0.6x` reverse).
///
/// Dangling-node probability mass is redistributed to the normalized personalized seed
/// distribution at every iteration. Results are sorted deterministically by
/// `(score DESC, node_id ASC)` and truncated to `config.top_k`.
pub fn run_personalized_pagerank(
    edges: &[PprEdge],
    seeds: &[(String, f32)],
    config: &PprConfig,
) -> Vec<(String, f32)> {
    if config.top_k == 0 || seeds.is_empty() {
        return Vec::new();
    }

    // 1. Aggregate valid positive seeds in deterministic key order.
    let mut seed_weights = BTreeMap::<&str, f64>::new();
    let mut total_seed_weight = 0.0_f64;
    for (node, weight) in seeds {
        if node.is_empty() || !weight.is_finite() || *weight <= 0.0 {
            continue;
        }
        let w = f64::from(*weight);
        *seed_weights.entry(node.as_str()).or_insert(0.0) += w;
        total_seed_weight += w;
    }
    if total_seed_weight <= 0.0 {
        return Vec::new();
    }

    // 2. Build deterministic lexicographical node ID table covering seeds and valid edges.
    let mut node_index = BTreeMap::<&str, usize>::new();
    for &seed_node in seed_weights.keys() {
        node_index.entry(seed_node).or_insert(0);
    }
    for edge in edges {
        if edge.src.is_empty()
            || edge.dst.is_empty()
            || !edge.weight.is_finite()
            || edge.weight <= 0.0
        {
            continue;
        }
        node_index.entry(edge.src.as_str()).or_insert(0);
        node_index.entry(edge.dst.as_str()).or_insert(0);
    }

    let mut id_to_name = Vec::<&str>::with_capacity(node_index.len());
    for (&name, slot) in &mut node_index {
        *slot = id_to_name.len();
        id_to_name.push(name);
    }
    let node_count = id_to_name.len();
    if node_count == 0 {
        return Vec::new();
    }

    // 3. Build bidirectional sparse adjacency (forward 1.0x, reverse 0.6x) and normalize out-weights.
    let mut raw_adj = vec![BTreeMap::<usize, f64>::new(); node_count];
    for edge in edges {
        if edge.src.is_empty()
            || edge.dst.is_empty()
            || edge.src == edge.dst
            || !edge.weight.is_finite()
            || edge.weight <= 0.0
        {
            continue;
        }
        let u = node_index[edge.src.as_str()];
        let v = node_index[edge.dst.as_str()];
        let w = f64::from(edge.weight);
        *raw_adj[u].entry(v).or_insert(0.0) += w * FORWARD_EDGE_MULTIPLIER;
        *raw_adj[v].entry(u).or_insert(0.0) += w * REVERSE_EDGE_MULTIPLIER;
    }

    let mut adj: Vec<Vec<(usize, f64)>> = Vec::with_capacity(node_count);
    for neighbors in raw_adj {
        let out_sum: f64 = neighbors.values().sum();
        if out_sum <= 0.0 {
            adj.push(Vec::new());
        } else {
            adj.push(
                neighbors
                    .into_iter()
                    .map(|(dst, w)| (dst, w / out_sum))
                    .collect(),
            );
        }
    }

    // 4. Construct normalized personalized teleport vector `p`.
    let mut personalization = vec![0.0_f64; node_count];
    for (&seed_node, &weight) in &seed_weights {
        let idx = node_index[seed_node];
        personalization[idx] = weight / total_seed_weight;
    }

    let damping = if config.damping.is_finite() {
        f64::from(config.damping).clamp(0.0, 1.0)
    } else {
        0.85
    };

    // 5. Power iterations with exact dangling-node mass redistribution to `personalization`.
    let mut rank = personalization.clone();
    let mut next = vec![0.0_f64; node_count];
    for _ in 0..config.iterations {
        let mut dangling_mass = 0.0_f64;
        for (u, neighbors) in adj.iter().enumerate() {
            if neighbors.is_empty() {
                dangling_mass += rank[u];
            }
        }

        let teleport_scale = (1.0 - damping) + damping * dangling_mass;
        for i in 0..node_count {
            next[i] = teleport_scale * personalization[i];
        }

        for (u, neighbors) in adj.iter().enumerate() {
            let mass = rank[u];
            if mass == 0.0 || neighbors.is_empty() {
                continue;
            }
            let contrib = damping * mass;
            for &(v, prob) in neighbors {
                next[v] += contrib * prob;
            }
        }

        std::mem::swap(&mut rank, &mut next);
    }

    // 6. Emit deterministic descending `(node_id, score)` list truncated to `top_k`.
    let mut scored: Vec<(String, f32)> = rank
        .into_iter()
        .enumerate()
        .filter_map(|(idx, score)| {
            let s = score as f32;
            (s > 0.0 && s.is_finite()).then(|| (id_to_name[idx].to_string(), s))
        })
        .collect();

    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(config.top_k);
    scored
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(src: &str, dst: &str, weight: f32) -> PprEdge {
        PprEdge {
            src: src.to_string(),
            dst: dst.to_string(),
            weight,
        }
    }

    #[test]
    fn multi_hop_associative_recall_propagates_across_hops_and_ignores_disconnected_nodes() {
        let edges = vec![
            edge("阿米娅", "罗德岛", 1.0),
            edge("阿米娅", "博士", 1.0),
            edge("阿米娅", "医疗部", 1.0),
            edge("罗德岛", "凯尔希", 1.0),
            edge("罗德岛", "工程部", 1.0),
            edge("罗德岛", "后勤部", 1.0),
            edge("凯尔希", "Mon3tr", 1.0),
            edge("凯尔希", "巴别塔", 1.0),
            edge("孤立节点A", "孤立节点B", 1.0),
        ];
        let seeds = vec![("阿米娅".to_string(), 1.0)];
        let results = run_personalized_pagerank(&edges, &seeds, &PprConfig::default());

        let total_mass: f32 = results.iter().map(|(_, s)| *s).sum();
        assert!(
            (total_mass - 1.0).abs() < 1e-4,
            "total probability mass must converge to 1.0, got {total_mass}"
        );

        let scores: BTreeMap<String, f32> = results.into_iter().collect();
        let amiya = *scores.get("阿米娅").expect("seed present");
        let rhodes = *scores.get("罗德岛").expect("1-hop present");
        let kaltsit = *scores.get("凯尔希").expect("2-hop present");
        let mon3tr = *scores.get("Mon3tr").expect("3-hop present");

        assert!(amiya > rhodes);
        assert!(rhodes > kaltsit);
        assert!(kaltsit > mon3tr);
        assert!(mon3tr > 0.0);
        assert!(!scores.contains_key("孤立节点A"));
        assert!(!scores.contains_key("孤立节点B"));
    }

    #[test]
    fn invalid_weights_and_empty_inputs_are_handled_safely() {
        let edges = vec![
            edge("a", "b", f32::NAN),
            edge("a", "c", -2.0),
            edge("a", "a", 1.0),
            edge("a", "d", 1.0),
        ];
        let seeds = vec![
            ("a".to_string(), 1.0),
            ("bad".to_string(), f32::NAN),
            ("neg".to_string(), -5.0),
        ];
        let results = run_personalized_pagerank(&edges, &seeds, &PprConfig::default());
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|(_, s)| s.is_finite() && *s > 0.0));
        assert!(run_personalized_pagerank(&edges, &[], &PprConfig::default()).is_empty());
        assert!(
            run_personalized_pagerank(
                &edges,
                &seeds,
                &PprConfig {
                    top_k: 0,
                    ..PprConfig::default()
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn forward_edges_are_preferred_over_reverse_edges_and_tie_breaks_are_deterministic() {
        let edges = vec![edge("A", "B_forward", 1.0), edge("C_reverse", "A", 1.0)];
        let seeds = vec![("A".to_string(), 1.0)];
        let results = run_personalized_pagerank(&edges, &seeds, &PprConfig::default());

        let scores: BTreeMap<String, f32> = results.iter().cloned().collect();
        assert!(
            scores["B_forward"] > scores["C_reverse"],
            "forward edge (1.0x) must outrank reverse edge (0.6x): {:?}",
            results
        );

        // Symmetric ties must sort lexicographically by node_id ASC.
        let sym_edges = vec![edge("root", "zeta", 1.0), edge("root", "alpha", 1.0)];
        let sym = run_personalized_pagerank(
            &sym_edges,
            &[("root".to_string(), 1.0)],
            &PprConfig::default(),
        );
        assert_eq!(sym[0].0, "root");
        assert_eq!(sym[1].0, "alpha");
        assert_eq!(sym[2].0, "zeta");
    }

    #[test]
    fn dangling_seed_preserves_full_probability_mass_and_respects_top_k() {
        let seeds = vec![("solo".to_string(), 2.0)];
        let results = run_personalized_pagerank(&[], &seeds, &PprConfig::default());
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "solo");
        assert!((results[0].1 - 1.0).abs() < 1e-5);

        let edges = vec![
            edge("s", "n1", 1.0),
            edge("s", "n2", 1.0),
            edge("s", "n3", 1.0),
        ];
        let capped = run_personalized_pagerank(
            &edges,
            &[("s".to_string(), 1.0)],
            &PprConfig {
                damping: 0.85,
                iterations: 20,
                top_k: 2,
            },
        );
        assert_eq!(capped.len(), 2);
    }
}
