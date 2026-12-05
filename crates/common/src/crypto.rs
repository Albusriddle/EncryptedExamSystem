//! 加密与密钥派生。两端（builder / client）共用，务必保持一致。

use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

/// 加密错误。
#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("AEAD 加密失败")]
    Encrypt,
    #[error("AEAD 解密失败（密钥错误或数据被篡改）")]
    Decrypt,
    #[error("密钥长度错误: 期望 32 字节, 实际 {0}")]
    BadKeyLen(usize),
    #[error("hex 解码失败: {0}")]
    Hex(#[from] hex::FromHexError),
    #[error("KDF 参数非法: {0}")]
    Kdf(String),
}

/// AES-256-GCM 随机 nonce 长度（96 bit）。
pub const NONCE_LEN: usize = 12;

/// 信封标签长度（字节）。
pub const TAG_LEN: usize = 8;

/// Argon2id 参数。
///
/// **参数随包一起存储**（写在 header 里），因此将来调参不会让旧包失效，
/// 单元测试也可以用廉价参数跑得飞快。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KdfParams {
    /// 内存成本（KiB）
    pub m_cost: u32,
    /// 迭代次数
    pub t_cost: u32,
    /// 并行度
    pub p_cost: u32,
}

impl Default for KdfParams {
    /// 生产参数：64 MiB / 3 轮 / 1 路。
    ///
    /// **数值来自本机实测（2026-10-22，20 线程 CPU）**：
    ///
    /// | 参数 | 单次 | 8 线程 10^5 | 8 线程 10^6 |
    /// |---|---|---|---|
    /// | 19 MiB / t=2（旧值） | 18.2 ms | **3.8 分钟** | 0.6 小时 |
    /// | 64 MiB / t=3（现值） | 92.2 ms | **19.2 分钟** | 3.2 小时 |
    /// | 256 MiB / t=3 | 392.6 ms | 81.8 分钟 | 13.6 小时 |
    ///
    /// 旧值把枚举成本低估了一个数量级（文档曾误称 67 分钟，实测仅 3.8 分钟）。
    /// 现值的代价：1000 名学生的包在 8 线程下约 12 秒构建，可接受。
    ///
    /// 注：学号是低熵数据，离线可验证就意味着最终可枚举——这里的参数只是
    /// 把成本抬高，不是密码学保证。
    fn default() -> Self {
        Self {
            m_cost: 65536,
            t_cost: 3,
            p_cost: 1,
        }
    }
}

impl KdfParams {
    /// `m_cost` 下限（KiB）。低于此值枚举成本过低。
    pub const MIN_M_COST: u32 = 8;
    /// `m_cost` 上限（KiB）。1 GiB。
    ///
    /// 必须有上限：参数来自**包内的 header**，而 argon2 crate 的
    /// `MAX_M_COST` 就是 `u32::MAX`（等于不设防）。一个 m_cost=4e9 的包
    /// 会让客户端尝试分配约 4 TB，直接 abort，且没有任何可读错误。
    pub const MAX_M_COST: u32 = 1_048_576;
    pub const MIN_T_COST: u32 = 1;
    pub const MAX_T_COST: u32 = 16;
    pub const MIN_P_COST: u32 = 1;
    pub const MAX_P_COST: u32 = 8;

    /// 校验参数范围。用于解析不可信输入（包内 header）。
    pub fn validate(&self) -> Result<(), CryptoError> {
        if self.m_cost < Self::MIN_M_COST || self.m_cost > Self::MAX_M_COST {
            return Err(CryptoError::Kdf(format!(
                "m_cost={} 超出允许范围 [{}, {}]",
                self.m_cost,
                Self::MIN_M_COST,
                Self::MAX_M_COST
            )));
        }
        if self.t_cost < Self::MIN_T_COST || self.t_cost > Self::MAX_T_COST {
            return Err(CryptoError::Kdf(format!(
                "t_cost={} 超出允许范围 [{}, {}]",
                self.t_cost,
                Self::MIN_T_COST,
                Self::MAX_T_COST
            )));
        }
        if self.p_cost < Self::MIN_P_COST || self.p_cost > Self::MAX_P_COST {
            return Err(CryptoError::Kdf(format!(
                "p_cost={} 超出允许范围 [{}, {}]",
                self.p_cost,
                Self::MIN_P_COST,
                Self::MAX_P_COST
            )));
        }
        Ok(())
    }

    /// 生产强度下限：低于此值，名单可在秒级被枚举完。
    ///
    /// 与管理端 `models.py::KdfParams` 的下限保持一致。
    pub const PROD_MIN_M_COST: u32 = 65_536;
    pub const PROD_MIN_T_COST: u32 = 3;
    /// 生产强度的 salt 最小字节数（管理端同值）。
    pub const PROD_MIN_SALT_LEN: usize = 16;

    /// 参数是否达到生产强度。
    ///
    /// 与 [`validate`](Self::validate) 的区别：
    /// - `validate` 只管"能不能安全地算"（防止 TB 级内存分配）；
    /// - 本函数管"够不够强"——m=8/t=1 能算，但枚举成本几乎为零。
    ///
    /// 为什么要单独有这一层：管理端有严格下限，但 `--manifest` 是文档化的
    /// 官方用法，手工写清单会完全绕过 Python 校验。实测 m=8/t=1 可以直接
    /// 打包成功，而这样的包枚举 10^5 个学号只需几秒。
    pub fn meets_production_strength(&self) -> bool {
        self.m_cost >= Self::PROD_MIN_M_COST && self.t_cost >= Self::PROD_MIN_T_COST
    }

    /// 仅供测试使用的最低成本参数。
    pub fn cheap_for_tests() -> Self {
        Self {
            m_cost: 8,
            t_cost: 1,
            p_cost: 1,
        }
    }

    fn to_argon2(self) -> Result<argon2::Params, CryptoError> {
        // 每次派生都先校验：无论参数来自 manifest 还是包内 header，
        // 都不可能绕开上限去申请巨量内存。
        self.validate()?;
        argon2::Params::new(self.m_cost, self.t_cost, self.p_cost, Some(32))
            .map_err(|e| CryptoError::Kdf(e.to_string()))
    }
}

/// 构建期 KDF 内存预算（字节）。
///
/// 信封是 `par_iter` 并行生成的，**每个线程一份 Argon2 工作内存**（≈ `m_cost` KiB）。
/// `m_cost` 上限本身是 1 GiB（为了兼容包内参数），但 20 线程 × 1 GiB 峰值 ≈ 20 GiB，
/// 手工清单/管理端把参数拉满就能让教师机 OOM 或长时间无响应（P3-5）。
/// 构建前按「线程数 × m_cost」估峰值并与本上限比较；4 GiB 覆盖生产默认
/// （64 MiB × 全核）与正常调参，又能拦住明显会 OOM 的组合。
pub const MAX_BUILD_KDF_PEAK_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// 每线程在 Argon2 工作内存之外的固定开销（字节）：栈 / 临时缓冲的保守估计。
const KDF_PER_THREAD_OVERHEAD_BYTES: u64 = 1024 * 1024;

/// 单个线程生成信封时的峰值内存（字节）。
fn kdf_thread_peak_bytes(m_cost: u32) -> u64 {
    (m_cost as u64)
        .saturating_mul(1024)
        .saturating_add(KDF_PER_THREAD_OVERHEAD_BYTES)
}

/// 估算并行生成信封时的峰值内存（字节）。
///
/// `parallel_threads` 应取**实际并行度**（rayon 的线程数，会被 `RAYON_NUM_THREADS`
/// 覆盖，而不是 `available_parallelism()`）与信封数中的较小者。
/// 每线程除 Argon2 工作内存外再加 1 MiB 保守结构开销（栈/临时缓冲）。
pub fn estimate_kdf_peak_bytes(kdf: KdfParams, parallel_threads: usize) -> u64 {
    let threads = parallel_threads.max(1) as u64;
    threads.saturating_mul(kdf_thread_peak_bytes(kdf.m_cost))
}

/// 当前并行度下预算允许的最大 `m_cost`（KiB）；连法定下限都放不进预算时返回 `None`。
///
/// 报错建议必须用它算，不能写死常量：预算按线程数平分，线程越多允许的 m_cost 越小。
/// 旧错误文案固定写「降到 262144 KiB（256 MiB）」，在 20 线程机器上照做仍被拒
/// （20 × 256 MiB = 5 GiB > 4 GiB），把教师逼进死胡同。
pub fn max_build_m_cost(parallel_threads: usize) -> Option<u32> {
    let threads = parallel_threads.max(1) as u64;
    let per_thread_budget = MAX_BUILD_KDF_PEAK_BYTES / threads;
    let m_cost = per_thread_budget
        .checked_sub(KDF_PER_THREAD_OVERHEAD_BYTES)?
        .saturating_div(1024)
        .min(KdfParams::MAX_M_COST as u64) as u32;
    (m_cost >= KdfParams::MIN_M_COST).then_some(m_cost)
}

/// 在给定 `m_cost` 下，预算允许的最大并行线程数（至少 1）。
///
/// 用于给出「降低并行度」的可行动建议：`RAYON_NUM_THREADS` 必须真的被预算检查读取，
/// 否则照做无效。
pub fn max_build_parallelism(m_cost: u32) -> usize {
    let per_thread = kdf_thread_peak_bytes(m_cost).max(1);
    (MAX_BUILD_KDF_PEAK_BYTES / per_thread).max(1) as usize
}

/// 构建前检查 KDF 内存预算：超出即拒绝，并给出**算过的、照做一定通过**的建议。
///
/// 只用于**构建期**（builder 打包）；读取包内 header 时仍用 [`KdfParams::validate`]
/// 的范围校验——旧包参数是既成事实，不能因为构建机内存不同就拒绝解开旧包。
pub fn check_build_kdf_budget(kdf: KdfParams, parallel_threads: usize) -> Result<(), CryptoError> {
    kdf.validate()?;
    let threads = parallel_threads.max(1);
    let peak = estimate_kdf_peak_bytes(kdf, threads);
    if peak > MAX_BUILD_KDF_PEAK_BYTES {
        let limit_gib = MAX_BUILD_KDF_PEAK_BYTES / (1024 * 1024 * 1024);
        // 两条出路都按当前参数现算，不写死常量（写死的建议在多核机器上会失效）。
        let m_hint = match max_build_m_cost(threads) {
            Some(m) => format!(
                "① 降低 m_cost：按当前 {threads} 个并行线程，预算内最多 {m} KiB（约 {} MiB），\
                 把清单的 kdf.m_cost 降到不超过它即可。",
                m / 1024
            ),
            None => format!("① 当前 {threads} 个并行线程下，连最小合法 m_cost 都放不进预算。"),
        };
        let weak_hint = if max_build_m_cost(threads).is_some_and(|m| m < KdfParams::PROD_MIN_M_COST)
        {
            format!(
                "\n   （该值低于生产下限 {} KiB，若确实要用还须加 --allow-weak-kdf，仅限演示；\
                 更推荐第②条。）",
                KdfParams::PROD_MIN_M_COST
            )
        } else {
            String::new()
        };
        let threads_hint = max_build_parallelism(kdf.m_cost);
        return Err(CryptoError::Kdf(format!(
            "KDF 内存预算超限：Argon2id m_cost={} KiB × {threads} 个并行线程 ≈ {} GiB，\
             超过构建安全上限 {limit_gib} GiB。\n\
             {m_hint}{weak_hint}\n\
             ② 降低并行度：设置环境变量 RAYON_NUM_THREADS={threads_hint} 后重试\
             （该变量会被本检查读取），可保留当前 m_cost。",
            kdf.m_cost,
            peak / (1024 * 1024 * 1024),
        )));
    }
    Ok(())
}

/// 从 64 位十六进制字符串解析主密钥（32 字节）。
///
/// P3：`hex::decode` 的中间 `Vec<u8>` 也是 master 明文。包进 `Zeroizing`，
/// drop 时清零，缩小崩溃转储/WER 全内存转储能命中的窗口。
pub fn master_from_hex(s: &str) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let bytes = Zeroizing::new(hex::decode(s.trim())?);
    if bytes.len() != 32 {
        return Err(CryptoError::BadKeyLen(bytes.len()));
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(Zeroizing::new(key))
}

/// 生成随机主密钥，返回 64 位 hex 字符串。
pub fn generate_master_hex() -> String {
    hex::encode(*random_key())
}

/// 生成 32 字节随机密钥。
pub fn random_key() -> Zeroizing<[u8; 32]> {
    use rand::RngCore;
    let mut key = [0u8; 32];
    rand::rng().fill_bytes(&mut key);
    Zeroizing::new(key)
}

/// HKDF-SHA256 派生子密钥。
///
/// `ikm` 为主密钥，`info` 为用途标签（如 "payload" / "bank" / "manifest"）。
pub fn hkdf_derive(ikm: &[u8; 32], salt: &[u8], info: &str) -> Zeroizing<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(Some(salt), ikm);
    let mut okm = [0u8; 32];
    hk.expand(info.as_bytes(), &mut okm)
        .expect("HKDF expand 32 bytes 永不失败");
    Zeroizing::new(okm)
}

/// AES-256-GCM 加密。返回 `nonce || ciphertext`。
pub fn encrypt(key: &[u8; 32], plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
    use rand::RngCore;
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| CryptoError::BadKeyLen(key.len()))?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = &Nonce::from(nonce_bytes);
    let ct = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| CryptoError::Encrypt)?;
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// AES-256-GCM 解密 `nonce || ciphertext`。
pub fn decrypt(key: &[u8; 32], data: &[u8], aad: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    if data.len() < NONCE_LEN {
        return Err(CryptoError::Decrypt);
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| CryptoError::BadKeyLen(key.len()))?;
    let mut nonce_arr = [0u8; NONCE_LEN];
    nonce_arr.copy_from_slice(&data[..NONCE_LEN]);
    let nonce = &Nonce::from(nonce_arr);
    let pt = cipher
        .decrypt(
            nonce,
            Payload {
                msg: &data[NONCE_LEN..],
                aad,
            },
        )
        .map_err(|_| CryptoError::Decrypt)?;
    Ok(Zeroizing::new(pt))
}

/// 学号入场密钥派生。
///
/// 用 Argon2id 把"每个候选学号一次尝试"的成本抬到约 40ms，
/// 从而把离线枚举名单的成本从"瞬间"抬到"数十分钟以上"。
pub fn session_entry_key(
    student_id: u64,
    session_id: u32,
    salt: &[u8],
    kdf: KdfParams,
    pin: Option<&str>,
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let mut input = Vec::with_capacity(24);
    input.extend_from_slice(&student_id.to_le_bytes());
    input.extend_from_slice(&session_id.to_le_bytes());
    // 旧包（无 PIN）绝不加任何前缀，保证 v3 包仍能解锁。
    if let Some(pin) = pin {
        input.extend_from_slice(b"pin:");
        input.extend_from_slice(pin.as_bytes());
    }
    let params = kdf.to_argon2()?;
    let argon = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut out = [0u8; 32];
    argon
        .hash_password_into(&input, salt, &mut out)
        .map_err(|e| CryptoError::Kdf(e.to_string()))?;
    Ok(Zeroizing::new(out))
}

/// 由入场密钥算出信封标签。
///
/// 标签让客户端 **只算一次 Argon2** 就能定位自己的信封，
/// 而不是对全部信封逐个尝试（1000 人时那是 40 秒 vs 40 毫秒的差别）。
///
/// 标签本身不额外泄漏信息：攻击者想用标签反查学号，
/// 仍然必须对每个候选学号跑一次 Argon2。
pub fn envelope_tag(key: &[u8; 32]) -> [u8; TAG_LEN] {
    let h = blake3::hash(key);
    let mut tag = [0u8; TAG_LEN];
    tag.copy_from_slice(&h.as_bytes()[..TAG_LEN]);
    tag
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_hex_roundtrip() {
        let hex_key = generate_master_hex();
        assert_eq!(hex_key.len(), 64);
        let key = master_from_hex(&hex_key).unwrap();
        assert_eq!(hex::encode(*key), hex_key);
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let key = [42u8; 32];
        let aad = b"test-aad";
        let msg = "保密考试系统 payload".as_bytes();
        let ct = encrypt(&key, msg, aad).unwrap();
        assert_ne!(&ct[NONCE_LEN..], msg);
        let pt = decrypt(&key, &ct, aad).unwrap();
        assert_eq!(&*pt, msg);
    }

    #[test]
    fn decrypt_with_wrong_key_fails() {
        let key = [1u8; 32];
        let wrong = [2u8; 32];
        let ct = encrypt(&key, b"secret", b"").unwrap();
        assert!(decrypt(&wrong, &ct, b"").is_err());
    }

    #[test]
    fn decrypt_with_wrong_aad_fails() {
        let key = [1u8; 32];
        let ct = encrypt(&key, b"secret", b"aad1").unwrap();
        assert!(decrypt(&key, &ct, b"aad2").is_err());
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let key = [7u8; 32];
        let mut ct = encrypt(&key, b"secret", b"").unwrap();
        let last = ct.len() - 1;
        ct[last] ^= 1;
        assert!(decrypt(&key, &ct, b"").is_err());
    }

    #[test]
    fn hkdf_is_deterministic() {
        let ikm = [9u8; 32];
        let a = hkdf_derive(&ikm, b"salt", "payload");
        let b = hkdf_derive(&ikm, b"salt", "payload");
        assert_eq!(*a, *b);
        let c = hkdf_derive(&ikm, b"salt", "stub");
        assert_ne!(*a, *c);
    }

    #[test]
    fn session_entry_key_deterministic() {
        let kdf = KdfParams::cheap_for_tests();
        let a = session_entry_key(2021001, 1, b"salt-123456789012", kdf, None).unwrap();
        let b = session_entry_key(2021001, 1, b"salt-123456789012", kdf, None).unwrap();
        assert_eq!(*a, *b);
        let c = session_entry_key(2021002, 1, b"salt-123456789012", kdf, None).unwrap();
        assert_ne!(*a, *c);
        let d = session_entry_key(2021001, 2, b"salt-123456789012", kdf, None).unwrap();
        assert_ne!(*a, *d);
        let e = session_entry_key(2021001, 1, b"salt-123456789012", kdf, Some("123456")).unwrap();
        assert_ne!(*a, *e);
        let f = session_entry_key(2021001, 1, b"salt-123456789012", kdf, Some("654321")).unwrap();
        assert_ne!(*e, *f);
    }

    /// 生产参数必须明显强于测试参数，防止有人误把 cheap 参数用于发布。
    #[test]
    fn production_kdf_params_are_strong() {
        let p = KdfParams::default();
        assert!(p.m_cost >= 65536, "内存成本过低，枚举会变得廉价");
        assert!(p.t_cost >= 3, "迭代次数过低");
    }

    /// 参数范围必须拦住极端值。
    ///
    /// 真实风险：header 里的 kdf 参数完全由包决定，而 argon2 crate
    /// 的 MAX_M_COST 就是 u32::MAX。没有上限时，一个手改的包能让
    /// 客户端尝试分配数 TB 内存并 abort。
    #[test]
    fn kdf_params_bounds_are_enforced() {
        let ok = KdfParams::default();
        assert!(ok.validate().is_ok(), "生产默认值必须通过");

        for bad in [
            KdfParams { m_cost: 0, ..ok },
            KdfParams {
                m_cost: 4_000_000_000,
                ..ok
            },
            KdfParams {
                m_cost: KdfParams::MAX_M_COST + 1,
                ..ok
            },
            KdfParams { t_cost: 0, ..ok },
            KdfParams { t_cost: 999, ..ok },
            KdfParams { p_cost: 0, ..ok },
            KdfParams { p_cost: 99, ..ok },
        ] {
            assert!(bad.validate().is_err(), "应当拒绝越界参数: {bad:?}");
        }
        assert!(KdfParams::cheap_for_tests().validate().is_ok());
    }

    /// 生产强度判定：默认参数通过，廉价参数不通过。
    #[test]
    fn production_strength_threshold() {
        assert!(KdfParams::default().meets_production_strength());
        assert!(!KdfParams::cheap_for_tests().meets_production_strength());
        assert!(
            !KdfParams {
                m_cost: 8,
                t_cost: 3,
                p_cost: 1
            }
            .meets_production_strength()
        );
        assert!(
            !KdfParams {
                m_cost: 65536,
                t_cost: 1,
                p_cost: 1
            }
            .meets_production_strength()
        );
        assert!(
            KdfParams {
                m_cost: 65536,
                t_cost: 3,
                p_cost: 1
            }
            .meets_production_strength()
        );
    }

    /// 越界参数在派生阶段就被挡住，不会真的去分配内存。
    #[test]
    fn oversized_m_cost_fails_before_allocating() {
        let bad = KdfParams {
            m_cost: u32::MAX,
            ..KdfParams::default()
        };
        let err = session_entry_key(1, 1, b"0123456789abcdef", bad, None).unwrap_err();
        assert!(
            matches!(err, CryptoError::Kdf(_)),
            "应返回 KDF 参数错误: {err}"
        );
    }

    #[test]
    fn envelope_tag_is_stable_and_short() {
        let k = [3u8; 32];
        assert_eq!(envelope_tag(&k), envelope_tag(&k));
        assert_eq!(envelope_tag(&k).len(), TAG_LEN);
        assert_ne!(envelope_tag(&k), envelope_tag(&[4u8; 32]));
    }

    /// P3-5：并行信封生成的峰值估算与预算拒绝。
    ///
    /// 淘汰「m_cost=1 GiB × 20 线程 ≈ 20 GiB」的组合（会让教师机 OOM），
    /// 同时保证生产默认参数在全核机器上仍可构建。
    #[test]
    fn build_kdf_memory_budget_is_enforced() {
        let default = KdfParams::default();
        // 生产默认 64 MiB × 20 线程 ≈ 1.25 GiB：必须放行
        assert!(
            check_build_kdf_budget(default, 20).is_ok(),
            "生产默认参数在全核机器上必须可构建"
        );
        // 1 GiB × 20 线程 ≈ 20 GiB：必须拒绝
        let huge = KdfParams {
            m_cost: KdfParams::MAX_M_COST,
            ..default
        };
        let err = check_build_kdf_budget(huge, 20).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("内存预算"), "预算错误必须说明原因: {msg}");
        assert!(
            msg.contains("RAYON_NUM_THREADS"),
            "必须给出「降低并行度」的可操作出路: {msg}"
        );
        // 1 GiB × 2 线程 ≈ 2 GiB：允许（历史上确有 1 GiB 参数的包）
        assert!(check_build_kdf_budget(huge, 2).is_ok());
        // 估算函数本身：线程数至少按 1 计
        assert_eq!(
            estimate_kdf_peak_bytes(default, 0),
            (default.m_cost as u64) * 1024 + 1024 * 1024
        );
        assert!(estimate_kdf_peak_bytes(default, 20) > estimate_kdf_peak_bytes(default, 2));
        // 越界参数仍先按 validate 拒绝
        let bad = KdfParams {
            m_cost: KdfParams::MAX_M_COST + 1,
            ..default
        };
        assert!(check_build_kdf_budget(bad, 1).is_err());
    }

    /// P2 回归：错误里的「降 m_cost」建议必须是**按当前并行度算出来的**，
    /// 照做一定通过；不能写死常量（旧文案固定 256 MiB，20 线程时照做仍被拒）。
    #[test]
    fn kdf_budget_suggestion_is_computed_and_feasible() {
        let default = KdfParams::default();
        let huge = KdfParams {
            m_cost: KdfParams::MAX_M_COST,
            ..default
        };
        for threads in [4usize, 8, 20, 64, 128, 256] {
            let err = check_build_kdf_budget(huge, threads).unwrap_err();
            let msg = err.to_string();
            let suggested = max_build_m_cost(threads)
                .unwrap_or_else(|| panic!("{threads} 线程下应有可行 m_cost：{msg}"));
            assert!(
                msg.contains(&suggested.to_string()),
                "错误文案必须带算出的建议值 {suggested}: {msg}"
            );
            // 照做必须真的通过（预算检查层面）。
            let fixed = KdfParams {
                m_cost: suggested,
                ..huge
            };
            assert!(
                check_build_kdf_budget(fixed, threads).is_ok(),
                "{threads} 线程下建议 m_cost={suggested} 仍被拒——建议不可行"
            );
            // 建议值必须是上界：再多 1 KiB 就超预算（否则说明算松了）。
            if suggested < KdfParams::MAX_M_COST {
                let stricter = KdfParams {
                    m_cost: suggested + 1,
                    ..huge
                };
                assert!(
                    check_build_kdf_budget(stricter, threads).is_err(),
                    "{threads} 线程下建议值 {suggested} 不是最大可行值"
                );
            }
        }
        // 旧文案的固定建议「256 MiB × 20 线程」= 5 GiB，本机实测仍被拒：
        // 新的建议值必须比它小，且文案里不再出现这个写死值。
        let msg = check_build_kdf_budget(huge, 20).unwrap_err().to_string();
        assert!(
            !msg.contains("262144") && !msg.contains("256 MiB"),
            "不应再出现写死的 256 MiB 建议: {msg}"
        );
        let suggested = max_build_m_cost(20).expect("20 线程有可行值");
        assert!(
            suggested < 262_144,
            "20 线程的建议值必须小于旧文案的 262144 KiB，实际 {suggested}"
        );
    }

    /// P2 回归：高核数构建机上生产默认参数会被拒，但建议的 m_cost / 线程数必须能走通。
    ///
    /// `4 GiB / (64 MiB + 1 MiB) = 64`：≥65 线程时默认参数即超预算。
    #[test]
    fn high_core_count_default_rejected_with_actionable_suggestion() {
        let default = KdfParams::default();
        // 63 线程：63 × 65 MiB ≈ 4.0 GiB 以内，仍可构建
        assert!(
            check_build_kdf_budget(default, 63).is_ok(),
            "63 线程时生产默认参数应仍可构建"
        );
        // 64 线程：64 × 65 MiB = 4.06 GiB，超预算
        let err = check_build_kdf_budget(default, 64).unwrap_err();
        let msg = err.to_string();
        let suggested = max_build_m_cost(64).expect("64 线程下仍有合法 m_cost");
        assert!(
            check_build_kdf_budget(
                KdfParams {
                    m_cost: suggested,
                    ..default
                },
                64
            )
            .is_ok()
        );
        assert!(
            msg.contains("RAYON_NUM_THREADS="),
            "必须给出降低并行度的具体线程数: {msg}"
        );
        // 按建议把线程数降到 max_build_parallelism，原参数应可通过。
        let threads = max_build_parallelism(default.m_cost);
        assert!(threads < 64, "建议线程数必须低于当前并行度");
        assert!(
            check_build_kdf_budget(default, threads).is_ok(),
            "按建议 RAYON_NUM_THREADS={threads} 应可通过预算检查"
        );
    }
}
