use std::sync::Arc;

use candle_core::{DType, Device, Module, Result, Tensor, bail};
use candle_nn::attention::{AttnMask, flash_attn};
use candle_nn::{Activation, Embedding, Linear, RmsNorm, VarBuilder, linear_b, linear_no_bias};
use serde::Deserialize;

use super::MAX_TOKENS;

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Config {
    vocab_size: usize,
    hidden_size: usize,
    intermediate_size: usize,
    num_hidden_layers: usize,
    num_attention_heads: usize,
    head_dim: usize,
    attention_bias: bool,
    num_key_value_heads: usize,
    max_position_embeddings: usize,
    rope_theta: f64,
    rms_norm_eps: f64,
    use_sliding_window: bool,
    hidden_act: Activation,
}

struct RotaryEmbedding {
    sin: Tensor,
    cos: Tensor,
}

impl RotaryEmbedding {
    fn new(dtype: DType, cfg: &Config, dev: &Device) -> Result<Self> {
        let dim = cfg.head_dim;
        let max_seq_len = cfg.max_position_embeddings.min(MAX_TOKENS);
        let inv_freq: Vec<f32> = (0..dim)
            .step_by(2)
            .map(|i| 1f32 / cfg.rope_theta.powf(i as f64 / dim as f64) as f32)
            .collect();
        let inv_freq_len = inv_freq.len();
        let inv_freq = Tensor::from_vec(inv_freq, (1, inv_freq_len), dev)?;
        let positions = Tensor::arange(0u32, max_seq_len as u32, dev)?
            .to_dtype(DType::F32)?
            .reshape((max_seq_len, 1))?;
        let freqs = positions.matmul(&inv_freq)?;
        Ok(Self {
            sin: freqs.sin()?.to_dtype(dtype)?,
            cos: freqs.cos()?.to_dtype(dtype)?,
        })
    }

    fn apply(&self, q: &Tensor, k: &Tensor) -> Result<(Tensor, Tensor)> {
        let (_, _, seq_len, _) = q.dims4()?;
        let cos = self.cos.narrow(0, 0, seq_len)?;
        let sin = self.sin.narrow(0, 0, seq_len)?;
        let q_embed = candle_nn::rotary_emb::rope(&q.contiguous()?, &cos, &sin)?;
        let k_embed = candle_nn::rotary_emb::rope(&k.contiguous()?, &cos, &sin)?;
        Ok((q_embed, k_embed))
    }
}

struct Mlp {
    gate_proj: Linear,
    up_proj: Linear,
    down_proj: Linear,
    act_fn: Activation,
}

impl Mlp {
    fn new(cfg: &Config, vb: VarBuilder) -> Result<Self> {
        Ok(Self {
            gate_proj: linear_no_bias(cfg.hidden_size, cfg.intermediate_size, vb.pp("gate_proj"))?,
            up_proj: linear_no_bias(cfg.hidden_size, cfg.intermediate_size, vb.pp("up_proj"))?,
            down_proj: linear_no_bias(cfg.intermediate_size, cfg.hidden_size, vb.pp("down_proj"))?,
            act_fn: cfg.hidden_act,
        })
    }
}

impl Module for Mlp {
    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let lhs = x.apply(&self.gate_proj)?.apply(&self.act_fn)?;
        let rhs = x.apply(&self.up_proj)?;
        (lhs * rhs)?.apply(&self.down_proj)
    }
}

struct Attention {
    q_proj: Linear,
    k_proj: Linear,
    v_proj: Linear,
    o_proj: Linear,
    q_norm: RmsNorm,
    k_norm: RmsNorm,
    num_heads: usize,
    num_kv_heads: usize,
    head_dim: usize,
    hidden_size: usize,
    rotary_emb: Arc<RotaryEmbedding>,
}

impl Attention {
    fn new(cfg: &Config, rotary_emb: Arc<RotaryEmbedding>, vb: VarBuilder) -> Result<Self> {
        if cfg.use_sliding_window {
            bail!("sliding window is not supported")
        }

        let head_dim = cfg.head_dim;
        let num_heads = cfg.num_attention_heads;
        let num_kv_heads = cfg.num_key_value_heads;
        let hidden_size = head_dim * num_heads;

        Ok(Self {
            q_proj: linear_b(
                cfg.hidden_size,
                num_heads * head_dim,
                cfg.attention_bias,
                vb.pp("q_proj"),
            )?,
            k_proj: linear_b(
                cfg.hidden_size,
                num_kv_heads * head_dim,
                cfg.attention_bias,
                vb.pp("k_proj"),
            )?,
            v_proj: linear_b(
                cfg.hidden_size,
                num_kv_heads * head_dim,
                cfg.attention_bias,
                vb.pp("v_proj"),
            )?,
            o_proj: linear_b(
                num_heads * head_dim,
                cfg.hidden_size,
                cfg.attention_bias,
                vb.pp("o_proj"),
            )?,
            q_norm: candle_nn::rms_norm(head_dim, cfg.rms_norm_eps, vb.pp("q_norm"))?,
            k_norm: candle_nn::rms_norm(head_dim, cfg.rms_norm_eps, vb.pp("k_norm"))?,
            num_heads,
            num_kv_heads,
            head_dim,
            hidden_size,
            rotary_emb,
        })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let (b, l, _) = x.dims3()?;

        let q = self
            .q_proj
            .forward(x)?
            .reshape((b, l, self.num_heads, self.head_dim))?
            .transpose(1, 2)?;
        let k = self
            .k_proj
            .forward(x)?
            .reshape((b, l, self.num_kv_heads, self.head_dim))?
            .transpose(1, 2)?;
        let v = self
            .v_proj
            .forward(x)?
            .reshape((b, l, self.num_kv_heads, self.head_dim))?
            .transpose(1, 2)?;

        let q = self.q_norm.forward(&q.flatten(0, 2)?)?.reshape((
            b,
            self.num_heads,
            l,
            self.head_dim,
        ))?;
        let k = self.k_norm.forward(&k.flatten(0, 2)?)?.reshape((
            b,
            self.num_kv_heads,
            l,
            self.head_dim,
        ))?;

        let (q, k) = self.rotary_emb.apply(&q, &k)?;

        let q = q.transpose(1, 2)?.contiguous()?;
        let k = k.transpose(1, 2)?.contiguous()?;
        let v = v.transpose(1, 2)?.contiguous()?;
        let scale = 1.0 / (self.head_dim as f32).sqrt();

        let ctx = match q.dtype() {
            DType::F32 => flash_attn::<f32>(&q, &k, &v, scale, AttnMask::causal(), None, None)?,
            other => {
                let q_f32 = q.to_dtype(DType::F32)?;
                let k_f32 = k.to_dtype(DType::F32)?;
                let v_f32 = v.to_dtype(DType::F32)?;
                flash_attn::<f32>(
                    &q_f32,
                    &k_f32,
                    &v_f32,
                    scale,
                    AttnMask::causal(),
                    None,
                    None,
                )?
                .to_dtype(other)?
            }
        };

        ctx.transpose(1, 2)?
            .reshape((b, l, self.hidden_size))?
            .apply(&self.o_proj)
    }
}

struct DecoderLayer {
    self_attn: Attention,
    mlp: Mlp,
    ln1: RmsNorm,
    ln2: RmsNorm,
}

impl DecoderLayer {
    fn new(cfg: &Config, rotary: Arc<RotaryEmbedding>, vb: VarBuilder) -> Result<Self> {
        Ok(Self {
            self_attn: Attention::new(cfg, rotary, vb.pp("self_attn"))?,
            mlp: Mlp::new(cfg, vb.pp("mlp"))?,
            ln1: candle_nn::rms_norm(cfg.hidden_size, cfg.rms_norm_eps, vb.pp("input_layernorm"))?,
            ln2: candle_nn::rms_norm(
                cfg.hidden_size,
                cfg.rms_norm_eps,
                vb.pp("post_attention_layernorm"),
            )?,
        })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let h = self.self_attn.forward(&self.ln1.forward(x)?)?;
        let x = (x + h)?;
        let h2 = self.ln2.forward(&x)?.apply(&self.mlp)?;
        x + h2
    }
}

pub(super) struct Qwen3Text {
    embed_tokens: Embedding,
    layers: Vec<DecoderLayer>,
    norm: RmsNorm,
}

impl Qwen3Text {
    pub(super) fn new(cfg: &Config, vb: VarBuilder) -> Result<Self> {
        if vb.dtype() == DType::F64 {
            bail!(
                "Qwen3 does not support f64; load weights as f32 or bf16 (CPU) or f16/bf16 (GPU)"
            );
        }
        let embed_tokens =
            candle_nn::embedding(cfg.vocab_size, cfg.hidden_size, vb.pp("model.embed_tokens"))?;
        let rotary = Arc::new(RotaryEmbedding::new(vb.dtype(), cfg, vb.device())?);
        let mut layers = Vec::with_capacity(cfg.num_hidden_layers);
        let vb_l = vb.pp("model.layers");
        for i in 0..cfg.num_hidden_layers {
            layers.push(DecoderLayer::new(cfg, Arc::clone(&rotary), vb_l.pp(i))?);
        }
        Ok(Self {
            embed_tokens,
            layers,
            norm: candle_nn::rms_norm(cfg.hidden_size, cfg.rms_norm_eps, vb.pp("model.norm"))?,
        })
    }

    pub(super) fn forward(&self, input: &Tensor) -> Result<Tensor> {
        let mut h = self.embed_tokens.forward(input)?;
        for layer in &self.layers {
            h = layer.forward(&h)?;
        }
        self.norm.forward(&h)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn test_config() -> Config {
        Config {
            vocab_size: 16,
            hidden_size: 16,
            intermediate_size: 24,
            num_hidden_layers: 2,
            num_attention_heads: 4,
            head_dim: 4,
            attention_bias: false,
            num_key_value_heads: 2,
            max_position_embeddings: 64,
            rope_theta: 10_000.0,
            rms_norm_eps: 1e-6,
            use_sliding_window: false,
            hidden_act: Activation::Silu,
        }
    }

    fn det_values(seed: u64, len: usize, scale: f64, bias: f64) -> Vec<f64> {
        let mut state = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let unit = ((state >> 33) as f64) / ((1u64 << 31) as f64) * 2.0 - 1.0;
                bias + unit * scale
            })
            .collect()
    }

    fn build_fixed_weights(cfg: &Config) -> HashMap<String, (Vec<usize>, Vec<f64>)> {
        let mut weights = HashMap::new();
        let mut add = |name: String, shape: Vec<usize>, seed: u64, scale: f64, bias: f64| {
            let len: usize = shape.iter().product();
            weights.insert(name, (shape, det_values(seed, len, scale, bias)));
        };
        let q_dim = cfg.num_attention_heads * cfg.head_dim;
        let kv_dim = cfg.num_key_value_heads * cfg.head_dim;
        // Bare safetensors keys (without "model." prefix), matching embedder.rs rename_f().
        add(
            "embed_tokens.weight".to_string(),
            vec![cfg.vocab_size, cfg.hidden_size],
            101,
            0.4,
            0.0,
        );
        for layer in 0..cfg.num_hidden_layers {
            let base = 1_000 * (layer as u64 + 1);
            add(
                format!("layers.{layer}.input_layernorm.weight"),
                vec![cfg.hidden_size],
                base + 1,
                0.15,
                1.0,
            );
            add(
                format!("layers.{layer}.post_attention_layernorm.weight"),
                vec![cfg.hidden_size],
                base + 2,
                0.15,
                1.0,
            );
            add(
                format!("layers.{layer}.self_attn.q_proj.weight"),
                vec![q_dim, cfg.hidden_size],
                base + 3,
                0.25,
                0.0,
            );
            add(
                format!("layers.{layer}.self_attn.k_proj.weight"),
                vec![kv_dim, cfg.hidden_size],
                base + 4,
                0.25,
                0.0,
            );
            add(
                format!("layers.{layer}.self_attn.v_proj.weight"),
                vec![kv_dim, cfg.hidden_size],
                base + 5,
                0.25,
                0.0,
            );
            add(
                format!("layers.{layer}.self_attn.o_proj.weight"),
                vec![cfg.hidden_size, q_dim],
                base + 6,
                0.25,
                0.0,
            );
            add(
                format!("layers.{layer}.self_attn.q_norm.weight"),
                vec![cfg.head_dim],
                base + 7,
                0.15,
                1.0,
            );
            add(
                format!("layers.{layer}.self_attn.k_norm.weight"),
                vec![cfg.head_dim],
                base + 8,
                0.15,
                1.0,
            );
            add(
                format!("layers.{layer}.mlp.gate_proj.weight"),
                vec![cfg.intermediate_size, cfg.hidden_size],
                base + 9,
                0.25,
                0.0,
            );
            add(
                format!("layers.{layer}.mlp.up_proj.weight"),
                vec![cfg.intermediate_size, cfg.hidden_size],
                base + 10,
                0.25,
                0.0,
            );
            add(
                format!("layers.{layer}.mlp.down_proj.weight"),
                vec![cfg.hidden_size, cfg.intermediate_size],
                base + 11,
                0.25,
                0.0,
            );
        }
        add(
            "norm.weight".to_string(),
            vec![cfg.hidden_size],
            9_999,
            0.15,
            1.0,
        );
        weights
    }

    fn rms_norm_f64(x: &[f64], w: &[f64], eps: f64) -> Vec<f64> {
        let mean_sq = x.iter().map(|v| v * v).sum::<f64>() / (x.len() as f64);
        let inv_rms = 1.0 / (mean_sq + eps).sqrt();
        x.iter().zip(w).map(|(v, g)| v * inv_rms * g).collect()
    }

    fn linear_f64(x: &[f64], w: &[f64], out_dim: usize, in_dim: usize) -> Vec<f64> {
        (0..out_dim)
            .map(|o| {
                let row = &w[o * in_dim..(o + 1) * in_dim];
                x.iter().zip(row).map(|(a, b)| a * b).sum::<f64>()
            })
            .collect()
    }

    fn apply_neox_rope_f64(vec: &mut [f64], pos: usize, rope_theta: f64) {
        let dim = vec.len();
        let half = dim / 2;
        for i in 0..half {
            let inv_freq = 1.0 / rope_theta.powf((2 * i) as f64 / dim as f64);
            let angle = (pos as f64) * inv_freq;
            let (s, c) = angle.sin_cos();
            let x0 = vec[i];
            let x1 = vec[i + half];
            vec[i] = x0 * c - x1 * s;
            vec[i + half] = x0 * s + x1 * c;
        }
    }

    /// Independent fp64 Qwen3 reference forward pass matching upstream `candle_transformers::models::qwen3`
    /// (RMSNorm, per-head QK-norm, NeoX half-split RoPE, causal GQA attention, SwiGLU MLP, final RMSNorm).
    fn reference_qwen3_forward_f64(
        cfg: &Config,
        weights: &HashMap<String, (Vec<usize>, Vec<f64>)>,
        tokens: &[u32],
    ) -> Vec<Vec<f64>> {
        let get = |name: &str| -> &[f64] { &weights[name].1 };
        let embed = get("embed_tokens.weight");
        let seq_len = tokens.len();
        let h_dim = cfg.hidden_size;
        let q_heads = cfg.num_attention_heads;
        let kv_heads = cfg.num_key_value_heads;
        let head_dim = cfg.head_dim;
        let kv_group = q_heads / kv_heads;
        let scale = 1.0 / (head_dim as f64).sqrt();

        let mut hidden: Vec<Vec<f64>> = tokens
            .iter()
            .map(|&tok| {
                let idx = tok as usize;
                embed[idx * h_dim..(idx + 1) * h_dim].to_vec()
            })
            .collect();

        for layer in 0..cfg.num_hidden_layers {
            let ln1_w = get(&format!("layers.{layer}.input_layernorm.weight"));
            let ln2_w = get(&format!("layers.{layer}.post_attention_layernorm.weight"));
            let q_w = get(&format!("layers.{layer}.self_attn.q_proj.weight"));
            let k_w = get(&format!("layers.{layer}.self_attn.k_proj.weight"));
            let v_w = get(&format!("layers.{layer}.self_attn.v_proj.weight"));
            let o_w = get(&format!("layers.{layer}.self_attn.o_proj.weight"));
            let qn_w = get(&format!("layers.{layer}.self_attn.q_norm.weight"));
            let kn_w = get(&format!("layers.{layer}.self_attn.k_norm.weight"));
            let gate_w = get(&format!("layers.{layer}.mlp.gate_proj.weight"));
            let up_w = get(&format!("layers.{layer}.mlp.up_proj.weight"));
            let down_w = get(&format!("layers.{layer}.mlp.down_proj.weight"));

            let normed: Vec<Vec<f64>> = hidden
                .iter()
                .map(|x| rms_norm_f64(x, ln1_w, cfg.rms_norm_eps))
                .collect();

            let mut qs = vec![vec![vec![0.0; head_dim]; q_heads]; seq_len];
            let mut ks = vec![vec![vec![0.0; head_dim]; kv_heads]; seq_len];
            let mut vs = vec![vec![vec![0.0; head_dim]; kv_heads]; seq_len];

            for pos in 0..seq_len {
                let q_flat = linear_f64(&normed[pos], q_w, q_heads * head_dim, h_dim);
                let k_flat = linear_f64(&normed[pos], k_w, kv_heads * head_dim, h_dim);
                let v_flat = linear_f64(&normed[pos], v_w, kv_heads * head_dim, h_dim);
                for h in 0..q_heads {
                    let mut qh = rms_norm_f64(
                        &q_flat[h * head_dim..(h + 1) * head_dim],
                        qn_w,
                        cfg.rms_norm_eps,
                    );
                    apply_neox_rope_f64(&mut qh, pos, cfg.rope_theta);
                    qs[pos][h] = qh;
                }
                for h in 0..kv_heads {
                    let mut kh = rms_norm_f64(
                        &k_flat[h * head_dim..(h + 1) * head_dim],
                        kn_w,
                        cfg.rms_norm_eps,
                    );
                    apply_neox_rope_f64(&mut kh, pos, cfg.rope_theta);
                    ks[pos][h] = kh;
                    vs[pos][h] = v_flat[h * head_dim..(h + 1) * head_dim].to_vec();
                }
            }

            let mut next_hidden = Vec::with_capacity(seq_len);
            for pos in 0..seq_len {
                let mut concat = Vec::with_capacity(q_heads * head_dim);
                for (h, q_head) in qs[pos].iter().enumerate() {
                    let kvh = h / kv_group;
                    let mut logits = Vec::with_capacity(pos + 1);
                    let mut max_logit = f64::NEG_INFINITY;
                    for k_pos in ks.iter().take(pos + 1) {
                        let dot: f64 = q_head.iter().zip(&k_pos[kvh]).map(|(a, b)| a * b).sum();
                        let scaled = dot * scale;
                        max_logit = max_logit.max(scaled);
                        logits.push(scaled);
                    }
                    let exps: Vec<f64> = logits.iter().map(|l| (l - max_logit).exp()).collect();
                    let denom: f64 = exps.iter().sum();
                    let mut ctx = vec![0.0; head_dim];
                    for (s, exp_v) in exps.iter().enumerate() {
                        let w_attn = exp_v / denom;
                        for d in 0..head_dim {
                            ctx[d] += w_attn * vs[s][kvh][d];
                        }
                    }
                    concat.extend(ctx);
                }
                let attn_out = linear_f64(&concat, o_w, h_dim, q_heads * head_dim);
                let after_attn: Vec<f64> = hidden[pos]
                    .iter()
                    .zip(&attn_out)
                    .map(|(a, b)| a + b)
                    .collect();
                let x2 = rms_norm_f64(&after_attn, ln2_w, cfg.rms_norm_eps);
                let gate = linear_f64(&x2, gate_w, cfg.intermediate_size, h_dim);
                let up = linear_f64(&x2, up_w, cfg.intermediate_size, h_dim);
                let act: Vec<f64> = gate
                    .iter()
                    .zip(&up)
                    .map(|(g, u)| (g / (1.0 + (-g).exp())) * u)
                    .collect();
                let mlp_out = linear_f64(&act, down_w, h_dim, cfg.intermediate_size);
                let final_pos: Vec<f64> = after_attn
                    .iter()
                    .zip(&mlp_out)
                    .map(|(a, b)| a + b)
                    .collect();
                next_hidden.push(final_pos);
            }
            hidden = next_hidden;
        }

        let norm_w = get("norm.weight");
        hidden
            .iter()
            .map(|x| rms_norm_f64(x, norm_w, cfg.rms_norm_eps))
            .collect()
    }

    fn var_builder_from_fixed_weights(
        weights: &HashMap<String, (Vec<usize>, Vec<f64>)>,
        dtype: DType,
    ) -> Result<VarBuilder<'static>> {
        let mut tensors = HashMap::with_capacity(weights.len());
        for (name, (shape, vals)) in weights {
            let f32_vals: Vec<f32> = vals.iter().map(|&v| v as f32).collect();
            let tensor =
                Tensor::from_vec(f32_vals, shape.as_slice(), &Device::Cpu)?.to_dtype(dtype)?;
            tensors.insert(name.clone(), tensor);
        }
        Ok(VarBuilder::from_tensors(tensors, dtype, &Device::Cpu)
            .rename_f(|name| name.strip_prefix("model.").unwrap_or(name).to_string()))
    }

    fn cosine_similarity(a: &[f64], b: &[f64]) -> f64 {
        let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let na = a.iter().map(|x| x * x).sum::<f64>().sqrt();
        let nb = b.iter().map(|x| x * x).sum::<f64>().sqrt();
        dot / (na * nb)
    }

    #[test]
    fn qwen3_embedding_backbone_matches_reference_numerical_vectors_and_causality() -> Result<()> {
        let cfg = test_config();
        let weights = build_fixed_weights(&cfg);
        let tokens = [1u32, 5, 9, 3];
        let expected = reference_qwen3_forward_f64(&cfg, &weights, &tokens);

        // 1. F32 forward matches independent fp64 Qwen3 reference across all 4 positions within 1e-5.
        let model_f32 =
            Qwen3Text::new(&cfg, var_builder_from_fixed_weights(&weights, DType::F32)?)?;
        let input = Tensor::new(&[tokens], &Device::Cpu)?;
        let out_f32 = model_f32.forward(&input)?;
        assert_eq!(out_f32.dims3()?, (1, 4, 16));
        assert_eq!(out_f32.dtype(), DType::F32);
        let actual_f32: Vec<Vec<f32>> = out_f32.squeeze(0)?.to_vec2()?;
        let mut max_diff_f32 = 0.0f64;
        for (pos, (act_row, exp_row)) in actual_f32.iter().zip(&expected).enumerate() {
            for (d, (&a, &e)) in act_row.iter().zip(exp_row).enumerate() {
                let diff = (a as f64 - e).abs();
                max_diff_f32 = max_diff_f32.max(diff);
                assert!(
                    diff < 1e-5,
                    "F32 mismatch at pos={pos} dim={d}: actual={a}, expected={e}, diff={diff}"
                );
            }
        }
        let last_f32: Vec<f64> = actual_f32[3].iter().map(|&v| v as f64).collect();
        assert!(cosine_similarity(&last_f32, &expected[3]) > 0.999_999);
        assert!(max_diff_f32 < 1e-5);

        // 2. F16 forward (production Qwen3-Embedding-0.6B dtype) stays numerically compatible with reference.
        let model_f16 =
            Qwen3Text::new(&cfg, var_builder_from_fixed_weights(&weights, DType::F16)?)?;
        let out_f16 = model_f16.forward(&input)?;
        assert_eq!(out_f16.dims3()?, (1, 4, 16));
        assert_eq!(out_f16.dtype(), DType::F16);
        let actual_f16: Vec<Vec<f32>> = out_f16.squeeze(0)?.to_dtype(DType::F32)?.to_vec2()?;
        let last_f16: Vec<f64> = actual_f16[3].iter().map(|&v| v as f64).collect();
        let max_diff_f16 = last_f16
            .iter()
            .zip(&expected[3])
            .map(|(a, e)| (a - e).abs())
            .fold(0.0f64, f64::max);
        // ARM64 CPUs with native FP16 (`gemm-f16` neonfp16 `vfmaq_f16`) accumulate matmul
        // directly in binary16 (~6 ULP drift across 2 layers), whereas x86_64 accumulates in f32.
        // Keep a tight cosine-similarity guard alongside the 1e-2 component tolerance.
        assert!(
            max_diff_f16 < 1e-2,
            "F16 last-token drift too large: {max_diff_f16}"
        );
        assert!(cosine_similarity(&last_f16, &expected[3]) > 0.9999);

        // 3. Causal attention check: changing token 3 must leave positions 0..3 unchanged while shifting position 3.
        let alt_input = Tensor::new(&[[1u32, 5, 9, 12]], &Device::Cpu)?;
        let alt_f32: Vec<Vec<f32>> = model_f32.forward(&alt_input)?.squeeze(0)?.to_vec2()?;
        for pos in 0..3 {
            let drift = actual_f32[pos]
                .iter()
                .zip(&alt_f32[pos])
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                drift < 1e-6,
                "causal leak detected at pos={pos}: drift={drift}"
            );
        }
        let pos3_shift = actual_f32[3]
            .iter()
            .zip(&alt_f32[3])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            pos3_shift > 0.05,
            "expected non-trivial shift at pos=3, got {pos3_shift}"
        );
        Ok(())
    }
}
