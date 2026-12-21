"""Pure-Python Reed-Solomon error correction over GF(2^8).

Uses primitive polynomial 0x11D (x^8 + x^4 + x^3 + x^2 + 1) and first
consecutive root (fcr) = 0. Supports standard RS(255, 255 - nsym) and shortened
codewords with zero external dependencies.
"""

from __future__ import annotations

from functools import lru_cache

_PRIM = 0x11D
_FIELD_MAX = 255

_EXP = [0] * 512
_LOG = [0] * 256
_x = 1
for _i in range(_FIELD_MAX):
    _EXP[_i] = _x
    _LOG[_x] = _i
    _x <<= 1
    if _x & 0x100:
        _x ^= _PRIM
for _i in range(_FIELD_MAX, 512):
    _EXP[_i] = _EXP[_i - _FIELD_MAX]


class RSUncorrectableError(ValueError):
    """Raised when a Reed-Solomon codeword contains too many errors to recover."""


def gf_mul(a: int, b: int) -> int:
    if a == 0 or b == 0:
        return 0
    return _EXP[_LOG[a] + _LOG[b]]


def gf_div(a: int, b: int) -> int:
    if b == 0:
        raise ZeroDivisionError("Division by zero in GF(2^8)")
    if a == 0:
        return 0
    return _EXP[_LOG[a] + _FIELD_MAX - _LOG[b]]


def gf_pow(a: int, power: int) -> int:
    if power == 0:
        return 1
    if a == 0:
        return 0
    return _EXP[(_LOG[a] * power) % _FIELD_MAX]


def gf_poly_mul(p: list[int], q: list[int]) -> list[int]:
    """Multiply two polynomials (highest degree first)."""
    out = [0] * (len(p) + len(q) - 1)
    for i, pi in enumerate(p):
        if pi == 0:
            continue
        log_pi = _LOG[pi]
        for j, qj in enumerate(q):
            if qj == 0:
                continue
            out[i + j] ^= _EXP[log_pi + _LOG[qj]]
    return out


def gf_poly_eval(poly: list[int] | bytes | bytearray, x: int) -> int:
    """Evaluate polynomial (highest degree first) at x using Horner's method."""
    if x == 0:
        return poly[-1]
    log_x = _LOG[x]
    acc = poly[0]
    exp = _EXP
    log = _LOG
    for coeff in poly[1:]:
        if acc != 0:
            acc = exp[log[acc] + log_x] ^ coeff
        else:
            acc = coeff
    return acc


@lru_cache(maxsize=16)
def rs_generator_poly(nsym: int) -> tuple[int, ...]:
    """Return cached RS generator polynomial (highest degree first) for fcr=0."""
    if nsym <= 0 or nsym >= _FIELD_MAX:
        raise ValueError(f"nsym must be in 1..254, got {nsym}")
    g = [1]
    for i in range(nsym):
        g = gf_poly_mul(g, [1, _EXP[i]])
    return tuple(g)


@lru_cache(maxsize=256)
def _gf_mul_table(factor: int) -> tuple[int, ...]:
    """Return cached 256-entry multiplication table for x * factor in GF(2^8)."""
    if factor == 0:
        return (0,) * 256
    log_f = _LOG[factor]
    exp = _EXP
    log = _LOG
    return tuple(0 if x == 0 else exp[log[x] + log_f] for x in range(256))


@lru_cache(maxsize=16)
def _rs_encode_table(nsym: int) -> tuple[tuple[int, ...], int, int]:
    """Return (table, top_shift, mask) for single-pass LFSR bigint RS encoding."""
    gen = rs_generator_poly(nsym)
    tail = gen[1:]
    exp = _EXP
    log = _LOG
    gen_logs = [log[c] if c != 0 else -1 for c in tail]
    entries: list[int] = []
    for coef in range(256):
        if coef == 0:
            entries.append(0)
        else:
            log_coef = log[coef]
            entries.append(
                int.from_bytes(
                    bytes(exp[log_coef + glog] if glog >= 0 else 0 for glog in gen_logs),
                    "big",
                )
            )
    return tuple(entries), (nsym - 1) * 8, (1 << (nsym * 8)) - 1


def rs_encode_block(data: bytes | bytearray, nsym: int) -> bytes:
    """Encode a data block with nsym Reed-Solomon parity bytes."""
    if nsym <= 0 or nsym >= _FIELD_MAX:
        raise ValueError(f"nsym must be in 1..254, got {nsym}")
    if len(data) + nsym > _FIELD_MAX:
        raise ValueError(
            f"Block too large for RS(255, {255 - nsym}): len(data)={len(data)}"
        )
    table, top_shift, mask = _rs_encode_table(nsym)
    reg = 0
    for b in data:
        reg = ((reg << 8) & mask) ^ table[b ^ (reg >> top_shift)]
    return bytes(data) + reg.to_bytes(nsym, "big")


def _calc_syndromes(msg: bytearray | bytes, nsym: int) -> list[int]:
    exp = _EXP
    msg0 = msg[0]
    tail = msg[1:]
    syndromes = [0] * nsym
    # i = 0 -> x = 1 (simple XOR of all bytes)
    s0 = msg0
    for b in tail:
        s0 ^= b
    syndromes[0] = s0
    for i in range(1, nsym):
        mul_row = _gf_mul_table(exp[i])
        acc = msg0
        for b in tail:
            acc = mul_row[acc] ^ b
        syndromes[i] = acc
    return syndromes


def rs_decode_block(codeword: bytes | bytearray, nsym: int) -> tuple[bytes, int]:
    """Decode an RS codeword and correct up to nsym // 2 byte errors.

    Returns (decoded_data_bytes, num_corrected_bytes).
    Raises RSUncorrectableError if errors exceed correction capacity or fail verification.
    """
    if nsym <= 0 or nsym >= _FIELD_MAX:
        raise ValueError(f"nsym must be in 1..254, got {nsym}")
    msg_len = len(codeword)
    if msg_len <= nsym or msg_len > _FIELD_MAX:
        raise ValueError(
            f"Invalid codeword length {msg_len} for nsym={nsym} (must be {nsym + 1}..255)"
        )

    syndromes = _calc_syndromes(codeword, nsym)
    if not any(syndromes):
        return bytes(codeword[:-nsym]), 0

    # Berlekamp-Massey (lowest-degree-first locator polynomial C(x), C[0] == 1)
    err_loc = [1]
    old_loc = [1]
    reg_len = 0
    shift = 1
    prev_disc = 1

    for n in range(nsym):
        disc = syndromes[n]
        for i in range(1, reg_len + 1):
            if i < len(err_loc):
                disc ^= gf_mul(err_loc[i], syndromes[n - i])
        if disc == 0:
            shift += 1
        else:
            temp = err_loc[:]
            coef = gf_div(disc, prev_disc)
            needed = len(old_loc) + shift
            if len(err_loc) < needed:
                err_loc.extend([0] * (needed - len(err_loc)))
            for i, bv in enumerate(old_loc):
                if bv:
                    err_loc[i + shift] ^= gf_mul(coef, bv)
            if 2 * reg_len <= n:
                reg_len = n + 1 - reg_len
                old_loc = temp
                prev_disc = disc
                shift = 1
            else:
                shift += 1

    while len(err_loc) > 1 and err_loc[-1] == 0:
        err_loc.pop()

    num_err = len(err_loc) - 1
    if num_err <= 0 or num_err * 2 > nsym:
        raise RSUncorrectableError(
            f"Too many errors to correct (locator degree {num_err}, max {nsym // 2})"
        )

    # Chien search: root alpha^(-p) corresponds to byte index (msg_len - 1 - p)
    err_positions: list[int] = []
    exp = _EXP
    log = _LOG
    # Track only non-zero locator terms (j >= 1) and advance by alpha^(-j) each step
    active_terms: list[int] = []
    step_tables: list[tuple[int, ...]] = []
    for j in range(1, len(err_loc)):
        c = err_loc[j]
        if c:
            active_terms.append(c)
            step_tables.append(_gf_mul_table(exp[_FIELD_MAX - j]))
    n_terms = len(active_terms)
    c0 = err_loc[0]
    for p in range(msg_len):
        val = c0
        for k in range(n_terms):
            t = active_terms[k]
            val ^= t
            active_terms[k] = step_tables[k][t]
        if val == 0:
            err_positions.append(p)

    if len(err_positions) != num_err:
        raise RSUncorrectableError(
            f"Chien search found {len(err_positions)} roots, expected {num_err}"
        )

    # Error evaluator polynomial Omega(x) = (S(x) * C(x)) mod x^nsym (lowest degree first)
    omega = [0] * nsym
    loc_len = len(err_loc)
    for i in range(nsym):
        acc = 0
        limit = min(loc_len, i + 1)
        for j in range(limit):
            c = err_loc[j]
            s = syndromes[i - j]
            if c and s:
                acc ^= exp[log[c] + log[s]]
        omega[i] = acc

    # Forney algorithm (fcr = 0): Y_k = X_k * Omega(X_k^-1) / C'(X_k^-1)
    repaired = bytearray(codeword)
    for p in err_positions:
        x_k = exp[p]
        x_inv = exp[(_FIELD_MAX - p) % _FIELD_MAX]
        log_x_inv = log[x_inv]

        # Evaluate Omega(x_inv)
        num = omega[0]
        x_pow = 0
        for c in omega[1:]:
            x_pow = (x_pow + log_x_inv) % _FIELD_MAX
            if c:
                num ^= exp[log[c] + x_pow]

        # Evaluate formal derivative C'(x_inv) = sum_{i odd} C[i] * x_inv^(i-1)
        den = 0
        for i in range(1, loc_len, 2):
            c = err_loc[i]
            if c:
                den ^= exp[log[c] + ((log_x_inv * (i - 1)) % _FIELD_MAX)]

        if den == 0:
            raise RSUncorrectableError("Zero denominator in Forney algorithm")

        magnitude = gf_mul(x_k, gf_div(num, den))
        repaired[msg_len - 1 - p] ^= magnitude

    # Verify all syndromes are now zero
    if any(_calc_syndromes(repaired, nsym)):
        raise RSUncorrectableError("Post-correction syndrome check failed")

    return bytes(repaired[:-nsym]), len(err_positions)
