//! Modelo lineal calibrado 100% local con hashing FNV-1a, SGD L2 y calibración de temperatura por Brier Score.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::store::{LabeledExample, PersistedWeights};

/// Dimensión fija del espacio disperso de características de System-One.
pub const FEATURE_DIM: usize = 1024;

const OVERLAP_IDX: usize = FEATURE_DIM - 2;
const BIAS_IDX: usize = FEATURE_DIM - 1;
const HASH_BUCKETS: usize = FEATURE_DIM - 2;
const MAX_QUERY_TOKENS: usize = 128;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

const SGD_EPOCHS: usize = 40;
const SGD_BASE_LR: f32 = 0.6;
const SGD_LR_DECAY: f32 = 0.04;
const SGD_L2_LAMBDA: f32 = 1e-4;
const TEMPERATURE_GRID: [f32; 8] = [0.4, 0.6, 0.8, 1.0, 1.25, 1.5, 2.0, 2.5];

/// Resumen métrico tras ejecutar un ciclo de entrenamiento supervisado.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrainingReport {
    pub labeled_examples: usize,
    pub accuracy: f32,
    pub brier_score: f32,
}

/// Modelo lineal multinomial calibrado por temperatura para decisiones discretas de System-One.
#[derive(Debug, Clone)]
pub struct CalibratedLinearModel {
    pub weights: Vec<f32>,
    pub overlap_weight: f32,
    pub temperature: f32,
    pub version: u64,
    pub accuracy: f32,
    pub brier_score: f32,
    pub labeled_count: usize,
    pub last_trained_at: Option<DateTime<Utc>>,
}

impl Default for CalibratedLinearModel {
    fn default() -> Self {
        Self {
            weights: vec![0.0; FEATURE_DIM],
            overlap_weight: 0.35,
            temperature: 1.5, // Calibración conservadora en arranque en frío
            version: 0,
            accuracy: 0.0,
            brier_score: 0.25,
            labeled_count: 0,
            last_trained_at: None,
        }
    }
}

impl CalibratedLinearModel {
    /// Serializa los pesos y parámetros de calibración para persistencia en SQLite.
    #[must_use]
    pub fn to_persisted(&self) -> PersistedWeights {
        PersistedWeights {
            weights: self.weights.clone(),
            overlap_weight: self.overlap_weight,
            temperature: self.temperature,
        }
    }

    /// Reconstruye un modelo calibrado a partir de un snapshot persistido en SQLite.
    #[must_use]
    pub fn from_persisted(
        persisted: PersistedWeights,
        version: u64,
        accuracy: f32,
        brier_score: f32,
        labeled_count: usize,
        last_trained_at: Option<DateTime<Utc>>,
    ) -> Self {
        let mut weights = persisted.weights;
        weights.resize(FEATURE_DIM, 0.0);

        Self {
            weights,
            overlap_weight: if persisted.overlap_weight.is_finite() {
                persisted.overlap_weight
            } else {
                0.35
            },
            temperature: if persisted.temperature.is_finite() && persisted.temperature > 0.0 {
                persisted.temperature
            } else {
                1.5
            },
            version,
            accuracy,
            brier_score,
            labeled_count,
            last_trained_at,
        }
    }

    /// Puntúa cada opción candidata combinando `priors`, el modelo lineal y solapamiento léxico,
    /// devolviendo `(best_index, probabilities)` con softmax numéricamente estable.
    #[must_use]
    pub fn score_choices(
        &self,
        domain: &str,
        state: &str,
        question: &str,
        choices: &[String],
        priors: &[f32],
    ) -> (usize, Vec<f32>) {
        if choices.is_empty() {
            return (0, Vec::new());
        }

        let temp = self.temperature.max(0.25);
        let query_tokens = collect_query_tokens(state, question);
        let mut logits = Vec::with_capacity(choices.len());

        for (idx, choice) in choices.iter().enumerate() {
            let prior = priors
                .get(idx)
                .copied()
                .filter(|p| p.is_finite())
                .unwrap_or(0.0);
            let features = extract_pair_features(domain, state, question, choice);
            let choice_tokens = tokenize_unicode(choice);
            let overlap = compute_lexical_overlap(&query_tokens, &choice_tokens);
            let dot = dot_sparse(&self.weights, &features);
            let logit = prior + (dot + self.overlap_weight * overlap) / temp;
            logits.push(logit);
        }

        let probs = softmax(&logits);
        let best_idx = argmax(&probs);
        (best_idx, probs)
    }

    /// Entrena desde pesos deterministas limpios mediante 40 épocas de SGD con regularización L2
    /// y calibra la temperatura sobre grilla minimizando el Brier Score multiclase.
    pub fn train(&mut self, examples: &[LabeledExample]) -> TrainingReport {
        let valid: Vec<&LabeledExample> = examples
            .iter()
            .filter(|ex| !ex.choices.is_empty() && ex.target_index < ex.choices.len())
            .collect();

        if valid.is_empty() {
            return TrainingReport {
                labeled_examples: self.labeled_count,
                accuracy: self.accuracy,
                brier_score: self.brier_score,
            };
        }

        struct CachedExample {
            choice_features: Vec<(Vec<(usize, f32)>, f32)>,
            target_index: usize,
            sample_weight: f32,
        }

        let cached: Vec<CachedExample> = valid
            .iter()
            .map(|ex| {
                let query_tokens = collect_query_tokens(&ex.state_summary, &ex.question);
                let choice_features = ex
                    .choices
                    .iter()
                    .map(|choice| {
                        let feats = extract_pair_features(
                            &ex.domain,
                            &ex.state_summary,
                            &ex.question,
                            choice,
                        );
                        let choice_tokens = tokenize_unicode(choice);
                        let overlap = compute_lexical_overlap(&query_tokens, &choice_tokens);
                        (feats, overlap)
                    })
                    .collect();

                let raw_reward = if ex.reward.is_finite() {
                    ex.reward
                } else {
                    1.0
                };

                CachedExample {
                    choice_features,
                    target_index: ex.target_index,
                    sample_weight: raw_reward.clamp(0.1, 2.0),
                }
            })
            .collect();

        let mut weights = vec![0.0_f32; FEATURE_DIM];
        let overlap_weight = 0.35_f32;
        let mut order: Vec<usize> = (0..cached.len()).collect();

        for epoch in 0..SGD_EPOCHS {
            let lr = SGD_BASE_LR / (1.0 + SGD_LR_DECAY * (epoch as f32));
            let decay_factor = (1.0 - lr * SGD_L2_LAMBDA).max(0.0);
            deterministic_shuffle(&mut order, epoch as u64);

            for &ex_idx in &order {
                let sample = &cached[ex_idx];
                let logits: Vec<f32> = sample
                    .choice_features
                    .iter()
                    .map(|(feats, overlap)| dot_sparse(&weights, feats) + overlap_weight * overlap)
                    .collect();

                let probs = softmax(&logits);

                for w in &mut weights {
                    *w *= decay_factor;
                }

                for (c_idx, (feats, _)) in sample.choice_features.iter().enumerate() {
                    let target = if c_idx == sample.target_index {
                        1.0_f32
                    } else {
                        0.0_f32
                    };
                    let grad_scale = sample.sample_weight * (probs[c_idx] - target);
                    for &(feat_idx, feat_val) in feats {
                        weights[feat_idx] -= lr * grad_scale * feat_val;
                    }
                }
            }
        }

        // Precalcula logits crudos para calibrar temperatura sin recomputar productos punto.
        let raw_logits_per_example: Vec<(Vec<f32>, usize)> = cached
            .iter()
            .map(|sample| {
                let logits = sample
                    .choice_features
                    .iter()
                    .map(|(feats, overlap)| dot_sparse(&weights, feats) + overlap_weight * overlap)
                    .collect();
                (logits, sample.target_index)
            })
            .collect();

        let mut best_temp = 1.0_f32;
        let mut best_brier = f32::INFINITY;
        let mut best_accuracy = 0.0_f32;

        for &candidate_temp in &TEMPERATURE_GRID {
            let temp = candidate_temp.max(0.25);
            let mut correct = 0usize;
            let mut brier_sum = 0.0_f32;

            for (raw_logits, target_index) in &raw_logits_per_example {
                let scaled: Vec<f32> = raw_logits.iter().map(|&l| l / temp).collect();
                let probs = softmax(&scaled);
                if argmax(&probs) == *target_index {
                    correct += 1;
                }

                let sample_brier: f32 = probs
                    .iter()
                    .enumerate()
                    .map(|(c_idx, &p)| {
                        let y = if c_idx == *target_index { 1.0 } else { 0.0 };
                        let diff = p - y;
                        diff * diff
                    })
                    .sum();
                brier_sum += sample_brier;
            }

            let n = raw_logits_per_example.len() as f32;
            let mean_brier = brier_sum / n;
            let acc = (correct as f32) / n;

            if mean_brier < best_brier - 1e-7 {
                best_brier = mean_brier;
                best_temp = candidate_temp;
                best_accuracy = acc;
            }
        }

        self.weights = weights;
        self.overlap_weight = overlap_weight;
        self.temperature = best_temp;
        self.accuracy = best_accuracy;
        self.brier_score = best_brier;
        self.labeled_count = cached.len();
        self.version = self.version.saturating_add(1);
        self.last_trained_at = Some(Utc::now());

        TrainingReport {
            labeled_examples: self.labeled_count,
            accuracy: self.accuracy,
            brier_score: self.brier_score,
        }
    }
}

/// Extrae un vector disperso normalizado en L2 de características `(índice, valor)`
/// en `[0..FEATURE_DIM)` mediante tokenización Unicode y hashing FNV-1a determinista.
#[must_use]
pub fn extract_pair_features(
    domain: &str,
    state_summary: &str,
    question: &str,
    choice: &str,
) -> Vec<(usize, f32)> {
    let mut dense = [0.0_f32; FEATURE_DIM];

    let domain_norm = normalize_domain(domain);
    let query_tokens = collect_query_tokens(state_summary, question);
    let choice_tokens = tokenize_unicode(choice);

    // 1. Unigramas de `(domain, choice)`
    let choice_joined = choice_tokens.join("_");
    let dom_choice_bucket = hash_parts(&["dc", &domain_norm, &choice_joined]);
    dense[dom_choice_bucket] += 1.0;

    for ct in &choice_tokens {
        let u_bucket = hash_parts(&["u", &domain_norm, ct]);
        dense[u_bucket] += 1.0;
    }

    // 2. Pares cruzados `token(state+question) x choice`
    for qt in &query_tokens {
        for ct in &choice_tokens {
            let x_dom_bucket = hash_parts(&["xd", &domain_norm, qt, ct]);
            dense[x_dom_bucket] += 1.0;

            let x_gen_bucket = hash_parts(&["xg", qt, ct]);
            dense[x_gen_bucket] += 0.5;
        }
    }

    // 3. Bigramas de `choice`
    for pair in choice_tokens.windows(2) {
        let bg_dom_bucket = hash_parts(&["bg", &domain_norm, &pair[0], &pair[1]]);
        dense[bg_dom_bucket] += 1.0;
    }

    // 4. Índices reservados: solapamiento léxico y bias constante
    dense[OVERLAP_IDX] = compute_lexical_overlap(&query_tokens, &choice_tokens);
    dense[BIAS_IDX] = 1.0;

    // 5. Normalización L2
    let norm_sq: f32 = dense.iter().map(|&v| v * v).sum();
    let norm = norm_sq.sqrt();
    if norm <= 1e-12 || !norm.is_finite() {
        return vec![(BIAS_IDX, 1.0)];
    }

    let inv_norm = 1.0 / norm;
    let mut sparse = Vec::new();
    for (idx, &val) in dense.iter().enumerate() {
        if val.abs() > 1e-12 {
            sparse.push((idx, val * inv_norm));
        }
    }
    sparse
}

/// Tokeniza texto Unicode alfanumérico en minúsculas (soportando español e inglés).
pub(crate) fn tokenize_unicode(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();

    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }

    if !current.is_empty() {
        tokens.push(current);
    }

    tokens
}

pub(crate) fn collect_query_tokens(state_summary: &str, question: &str) -> Vec<String> {
    let mut tokens = tokenize_unicode(state_summary);
    tokens.extend(tokenize_unicode(question));
    if tokens.len() > MAX_QUERY_TOKENS {
        tokens.truncate(MAX_QUERY_TOKENS);
    }
    tokens
}

pub(crate) fn compute_lexical_overlap(query_tokens: &[String], choice_tokens: &[String]) -> f32 {
    if query_tokens.is_empty() || choice_tokens.is_empty() {
        return 0.0;
    }
    let query_set: HashSet<&str> = query_tokens.iter().map(String::as_str).collect();
    let choice_set: HashSet<&str> = choice_tokens.iter().map(String::as_str).collect();
    let hits = choice_set.intersection(&query_set).count();
    (hits as f32) / (choice_set.len() as f32)
}

fn normalize_domain(domain: &str) -> String {
    let tokens = tokenize_unicode(domain);
    if tokens.is_empty() {
        "general".to_string()
    } else {
        tokens.join("_")
    }
}

fn hash_parts(parts: &[&str]) -> usize {
    let mut hash = FNV_OFFSET_BASIS;
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            hash ^= 0xff;
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        for &byte in part.as_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }
    (hash as usize) % HASH_BUCKETS
}

fn dot_sparse(weights: &[f32], features: &[(usize, f32)]) -> f32 {
    features
        .iter()
        .map(|&(idx, val)| weights.get(idx).copied().unwrap_or(0.0) * val)
        .sum()
}

fn softmax(logits: &[f32]) -> Vec<f32> {
    if logits.is_empty() {
        return Vec::new();
    }
    let max_logit = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut probs: Vec<f32> = logits
        .iter()
        .map(|&l| (l - max_logit).clamp(-80.0, 0.0).exp())
        .collect();
    let sum: f32 = probs.iter().sum();
    if sum > 0.0 && sum.is_finite() {
        for p in &mut probs {
            *p /= sum;
        }
    } else {
        let uniform = 1.0 / (probs.len() as f32);
        probs.fill(uniform);
    }
    probs
}

fn argmax(values: &[f32]) -> usize {
    let mut best_idx = 0;
    let mut best_val = f32::NEG_INFINITY;
    for (idx, &val) in values.iter().enumerate() {
        if val > best_val {
            best_val = val;
            best_idx = idx;
        }
    }
    best_idx
}

fn deterministic_shuffle(order: &mut [usize], epoch_seed: u64) {
    let n = order.len();
    if n <= 1 {
        return;
    }
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ epoch_seed.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    for i in (1..n).rev() {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let rnd = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        let j = (rnd as usize) % (i + 1);
        order.swap(i, j);
    }
}
