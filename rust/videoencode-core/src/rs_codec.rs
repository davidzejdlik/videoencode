use crate::error::{CoreError, Result};

const PRIM: u16 = 0x11D;
const FIELD_MAX: usize = 255;

const fn build_tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < FIELD_MAX {
        exp[i] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if (x & 0x100) != 0 {
            x ^= PRIM;
        }
        i += 1;
    }
    let mut j = FIELD_MAX;
    while j < 512 {
        exp[j] = exp[j - FIELD_MAX];
        j += 1;
    }
    (exp, log)
}

const TABLES: ([u8; 512], [u8; 256]) = build_tables();
const EXP: &[u8; 512] = &TABLES.0;
const LOG: &[u8; 256] = &TABLES.1;

#[inline]
pub fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        EXP[LOG[a as usize] as usize + LOG[b as usize] as usize]
    }
}

#[inline]
pub fn gf_div(a: u8, b: u8) -> Result<u8> {
    if b == 0 {
        return Err(CoreError::UncorrectableRS(
            "Division by zero in GF(2^8)".to_string(),
        ));
    }
    if a == 0 {
        return Ok(0);
    }
    Ok(EXP[LOG[a as usize] as usize + FIELD_MAX - LOG[b as usize] as usize])
}

#[inline]
pub fn gf_pow(a: u8, power: usize) -> u8 {
    if power == 0 {
        return 1;
    }
    if a == 0 {
        return 0;
    }
    EXP[(LOG[a as usize] as usize * power) % FIELD_MAX]
}

pub fn gf_poly_mul(p: &[u8], q: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; p.len() + q.len() - 1];
    for (i, &pi) in p.iter().enumerate() {
        if pi == 0 {
            continue;
        }
        let log_pi = LOG[pi as usize] as usize;
        for (j, &qj) in q.iter().enumerate() {
            if qj == 0 {
                continue;
            }
            out[i + j] ^= EXP[log_pi + LOG[qj as usize] as usize];
        }
    }
    out
}

pub fn rs_generator_poly(nsym: usize) -> Result<Vec<u8>> {
    if nsym == 0 || nsym >= FIELD_MAX {
        return Err(CoreError::InvalidInput(format!(
            "nsym must be in 1..254, got {nsym}"
        )));
    }
    let mut g = vec![1u8];
    for &exp_i in EXP.iter().take(nsym) {
        g = gf_poly_mul(&g, &[1u8, exp_i]);
    }
    Ok(g)
}

pub fn rs_encode_block(data: &[u8], nsym: usize) -> Result<Vec<u8>> {
    if nsym == 0 || nsym >= FIELD_MAX {
        return Err(CoreError::InvalidInput(format!(
            "nsym must be in 1..254, got {nsym}"
        )));
    }
    if data.len() + nsym > FIELD_MAX {
        return Err(CoreError::InvalidInput(format!(
            "Block too large for RS(255, {}): len(data)={}",
            FIELD_MAX - nsym,
            data.len()
        )));
    }

    let gen = rs_generator_poly(nsym)?;
    let tail = &gen[1..];
    let mut reg = vec![0u8; nsym];

    for &b in data {
        let fb = b ^ reg[0];
        reg.copy_within(1..nsym, 0);
        reg[nsym - 1] = 0;
        if fb != 0 {
            let log_fb = LOG[fb as usize] as usize;
            for (r, &g_coef) in reg.iter_mut().zip(tail.iter()) {
                if g_coef != 0 {
                    *r ^= EXP[log_fb + LOG[g_coef as usize] as usize];
                }
            }
        }
    }

    let mut out = Vec::with_capacity(data.len() + nsym);
    out.extend_from_slice(data);
    out.extend_from_slice(&reg);
    Ok(out)
}

fn calc_syndromes(msg: &[u8], nsym: usize) -> Vec<u8> {
    let mut syndromes = vec![0u8; nsym];
    let msg0 = msg[0];
    let tail = &msg[1..];

    let mut s0 = msg0;
    for &b in tail {
        s0 ^= b;
    }
    syndromes[0] = s0;

    for (i, syn) in syndromes.iter_mut().enumerate().skip(1) {
        let log_alpha = LOG[EXP[i] as usize] as usize;
        let mut acc = msg0;
        for &b in tail {
            if acc != 0 {
                acc = EXP[LOG[acc as usize] as usize + log_alpha] ^ b;
            } else {
                acc = b;
            }
        }
        *syn = acc;
    }
    syndromes
}

pub fn rs_decode_block(codeword: &[u8], nsym: usize) -> Result<(Vec<u8>, usize)> {
    if nsym == 0 || nsym >= FIELD_MAX {
        return Err(CoreError::InvalidInput(format!(
            "nsym must be in 1..254, got {nsym}"
        )));
    }
    let msg_len = codeword.len();
    if msg_len <= nsym || msg_len > FIELD_MAX {
        return Err(CoreError::InvalidInput(format!(
            "Invalid codeword length {msg_len} for nsym={nsym} (must be {}..255)",
            nsym + 1
        )));
    }

    let syndromes = calc_syndromes(codeword, nsym);
    if syndromes.iter().all(|&s| s == 0) {
        return Ok((codeword[..msg_len - nsym].to_vec(), 0));
    }

    // Berlekamp-Massey (lowest-degree-first locator polynomial C(x), C[0] == 1)
    let mut err_loc = vec![1u8];
    let mut old_loc = vec![1u8];
    let mut reg_len = 0usize;
    let mut shift = 1usize;
    let mut prev_disc = 1u8;

    for n in 0..nsym {
        let mut disc = syndromes[n];
        for i in 1..=reg_len {
            if i < err_loc.len() {
                disc ^= gf_mul(err_loc[i], syndromes[n - i]);
            }
        }
        if disc == 0 {
            shift += 1;
        } else {
            let temp = err_loc.clone();
            let coef = gf_div(disc, prev_disc)?;
            let needed = old_loc.len() + shift;
            if err_loc.len() < needed {
                err_loc.resize(needed, 0);
            }
            for (i, &bv) in old_loc.iter().enumerate() {
                if bv != 0 {
                    err_loc[i + shift] ^= gf_mul(coef, bv);
                }
            }
            if 2 * reg_len <= n {
                reg_len = n + 1 - reg_len;
                old_loc = temp;
                prev_disc = disc;
                shift = 1;
            } else {
                shift += 1;
            }
        }
    }

    while err_loc.len() > 1 && *err_loc.last().unwrap() == 0 {
        err_loc.pop();
    }

    let num_err = err_loc.len() - 1;
    if num_err == 0 || num_err * 2 > nsym {
        return Err(CoreError::UncorrectableRS(format!(
            "Too many errors to correct (locator degree {num_err}, max {})",
            nsym / 2
        )));
    }

    // Chien search: root alpha^(-p) corresponds to byte index (msg_len - 1 - p)
    let mut err_positions = Vec::with_capacity(num_err);
    let mut active_terms: Vec<u8> = Vec::new();
    let mut step_logs: Vec<usize> = Vec::new();
    for (j, &c) in err_loc.iter().enumerate().skip(1) {
        if c != 0 {
            active_terms.push(c);
            step_logs.push(LOG[EXP[FIELD_MAX - j] as usize] as usize);
        }
    }
    let c0 = err_loc[0];
    for p in 0..msg_len {
        let mut val = c0;
        for (term, &step_log) in active_terms.iter_mut().zip(step_logs.iter()) {
            let t = *term;
            val ^= t;
            *term = if t == 0 {
                0
            } else {
                EXP[LOG[t as usize] as usize + step_log]
            };
        }
        if val == 0 {
            err_positions.push(p);
        }
    }

    if err_positions.len() != num_err {
        return Err(CoreError::UncorrectableRS(format!(
            "Chien search found {} roots, expected {num_err}",
            err_positions.len()
        )));
    }

    // Error evaluator polynomial Omega(x) = (S(x) * C(x)) mod x^nsym
    let mut omega = vec![0u8; nsym];
    let loc_len = err_loc.len();
    for i in 0..nsym {
        let mut acc = 0u8;
        let limit = loc_len.min(i + 1);
        for j in 0..limit {
            let c = err_loc[j];
            let s = syndromes[i - j];
            if c != 0 && s != 0 {
                acc ^= EXP[LOG[c as usize] as usize + LOG[s as usize] as usize];
            }
        }
        omega[i] = acc;
    }

    // Forney algorithm (fcr = 0)
    let mut repaired = codeword.to_vec();
    for &p in &err_positions {
        let x_k = EXP[p];
        let x_inv = EXP[(FIELD_MAX - p) % FIELD_MAX];
        let log_x_inv = LOG[x_inv as usize] as usize;

        let mut num = omega[0];
        let mut x_pow = 0usize;
        for &c in &omega[1..] {
            x_pow = (x_pow + log_x_inv) % FIELD_MAX;
            if c != 0 {
                num ^= EXP[LOG[c as usize] as usize + x_pow];
            }
        }

        let mut den = 0u8;
        for i in (1..loc_len).step_by(2) {
            let c = err_loc[i];
            if c != 0 {
                den ^= EXP[LOG[c as usize] as usize + ((log_x_inv * (i - 1)) % FIELD_MAX)];
            }
        }

        if den == 0 {
            return Err(CoreError::UncorrectableRS(
                "Zero denominator in Forney algorithm".to_string(),
            ));
        }

        let magnitude = gf_mul(x_k, gf_div(num, den)?);
        repaired[msg_len - 1 - p] ^= magnitude;
    }

    if calc_syndromes(&repaired, nsym).iter().any(|&s| s != 0) {
        return Err(CoreError::UncorrectableRS(
            "Post-correction syndrome check failed".to_string(),
        ));
    }

    Ok((repaired[..msg_len - nsym].to_vec(), err_positions.len()))
}

pub fn encode_interleaved_rs(rs_data: &[u8], num_cw: usize, nsym: usize) -> Result<Vec<u8>> {
    let k = FIELD_MAX - nsym;
    let expected = num_cw * k;
    if rs_data.len() != expected {
        return Err(CoreError::InvalidInput(format!(
            "Expected {expected} RS data bytes, got {}",
            rs_data.len()
        )));
    }
    let mut interleaved = vec![0u8; num_cw * FIELD_MAX];
    for j in 0..num_cw {
        let cw = rs_encode_block(&rs_data[j * k..(j + 1) * k], nsym)?;
        for (i, &b) in cw.iter().enumerate() {
            interleaved[i * num_cw + j] = b;
        }
    }
    Ok(interleaved)
}

pub fn decode_interleaved_rs(
    raw_bytes: &[u8],
    num_cw: usize,
    nsym: usize,
) -> Result<(Vec<u8>, usize)> {
    let rs_total = num_cw * FIELD_MAX;
    if raw_bytes.len() < rs_total {
        return Err(CoreError::UncorrectableRS(format!(
            "Frame bytes too short: got {}, need {rs_total}",
            raw_bytes.len()
        )));
    }
    let k = FIELD_MAX - nsym;
    let mut out = Vec::with_capacity(num_cw * k);
    let mut total_corrected = 0usize;
    let mut cw = [0u8; FIELD_MAX];

    for j in 0..num_cw {
        for (i, slot) in cw.iter_mut().enumerate() {
            *slot = raw_bytes[i * num_cw + j];
        }
        let (decoded, corrected) = rs_decode_block(&cw, nsym)?;
        out.extend_from_slice(&decoded);
        total_corrected += corrected;
    }

    Ok((out, total_corrected))
}
