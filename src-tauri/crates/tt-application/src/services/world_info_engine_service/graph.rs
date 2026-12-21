use std::collections::{HashMap, HashSet};

use crate::errors::ApplicationError;
use tt_ports::repositories::world_info_repository::WorldEdge;

use super::WorldInfoEngineService;

impl WorldInfoEngineService {
    /// Rebuilds the deterministic entity-relation edges for `book_name` and persists them
    /// atomically into SQLite `world_edges` inside a single SQLite write transaction.
    pub async fn sync_book_graph(&self, book_name: &str) -> Result<usize, ApplicationError> {
        Ok(self
            .world_info_repository
            .rebuild_book_edges(book_name)
            .await?)
    }

    /// Expands seed entries `(book_name, uid)` bidirectionally across SQLite `world_edges` up to
    /// `max_depth` hops, filtering edges below `min_edge_weight` and accumulating weights onto
    /// reachable non-seed neighbors.
    pub(super) async fn expand_graph_neighbors(
        &self,
        seeds: &[(String, i64)],
        target_books: &[String],
        max_depth: usize,
        min_edge_weight: f32,
        diagnostics: &mut Vec<String>,
    ) -> Result<Vec<((String, i64), f32)>, ApplicationError> {
        if seeds.is_empty() {
            diagnostics.push("graph: skipped (no seed hits from prior recall stages)".to_string());
            return Ok(Vec::new());
        }
        if max_depth == 0 {
            diagnostics.push("graph: skipped (graph_max_depth=0)".to_string());
            return Ok(Vec::new());
        }

        let edges = self
            .world_info_repository
            .list_edges_for_entries(seeds, target_books, max_depth)
            .await
            .map_err(|err| {
                ApplicationError::InternalError(format!(
                    "WorldInfo SQLite graph traversal failed for books {:?}: {err}",
                    target_books
                ))
            })?;

        if edges.is_empty() {
            diagnostics.push(format!(
                "graph: no world_edges found for {} seed(s) in books [{}]",
                seeds.len(),
                target_books.join(", ")
            ));
            return Ok(Vec::new());
        }

        let filtered_edges: Vec<&WorldEdge> = edges
            .iter()
            .filter(|edge| {
                edge.weight.is_finite()
                    && edge.weight >= min_edge_weight
                    && !(edge.source_book == edge.target_book && edge.source_uid == edge.target_uid)
            })
            .collect();

        let mut weights = HashMap::<(String, i64), f32>::new();

        // Run hop-bounded bidirectional expansion per seed so every seed excludes itself while
        // still allowing mutually linked seeds (e.g. recursive GreenLight hits) to reinforce each
        // other with `WorldInfoRecallSource::Graph` attribution.
        for seed in seeds {
            let mut visited: HashSet<(String, i64)> = HashSet::from([seed.clone()]);
            let mut frontier: HashSet<(String, i64)> = HashSet::from([seed.clone()]);
            let mut used_edges = vec![false; filtered_edges.len()];

            for _hop in 0..max_depth {
                if frontier.is_empty() {
                    break;
                }
                let mut next_frontier = HashSet::<(String, i64)>::new();
                for (idx, edge) in filtered_edges.iter().enumerate() {
                    if used_edges[idx] {
                        continue;
                    }
                    let src = (edge.source_book.clone(), edge.source_uid);
                    let dst = (edge.target_book.clone(), edge.target_uid);
                    let src_in_frontier = frontier.contains(&src);
                    let dst_in_frontier = frontier.contains(&dst);
                    if !src_in_frontier && !dst_in_frontier {
                        continue;
                    }
                    used_edges[idx] = true;

                    if src_in_frontier && &dst != seed {
                        *weights.entry(dst.clone()).or_insert(0.0) += edge.weight;
                        if !visited.contains(&dst) {
                            next_frontier.insert(dst);
                        }
                    }
                    if dst_in_frontier && &src != seed {
                        *weights.entry(src.clone()).or_insert(0.0) += edge.weight;
                        if !visited.contains(&src) {
                            next_frontier.insert(src);
                        }
                    }
                }
                visited.extend(next_frontier.iter().cloned());
                frontier = next_frontier;
            }
        }

        if weights.is_empty() {
            diagnostics.push(format!(
                "graph: {} edge(s) inspected for {} seed(s) yielded 0 qualifying non-seed neighbors (min_edge_weight={min_edge_weight})",
                edges.len(),
                seeds.len()
            ));
            return Ok(Vec::new());
        }

        let mut ranked: Vec<((String, i64), f32)> = weights.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(ranked)
    }
}
