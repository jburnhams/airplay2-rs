//! Dynamic Predictor

const AINIT: i32 = 38;
const BINIT: i32 = -29;
const CINIT: i32 = -2;

pub const DENSHIFT_DEFAULT: u32 = 9;

/// Note: Assumes that the input coefs is already zeroed out
pub fn init_coefs(coefs: &mut [i16], denshift: u32) {
    let den = 1i32 << denshift;

    coefs[0] = ((AINIT * den) >> 4) as i16;
    coefs[1] = ((BINIT * den) >> 4) as i16;
    coefs[2] = ((CINIT * den) >> 4) as i16;
}

/// Predict `input` into residuals `pc1`, adapting `coefs` as it goes.
///
/// All arithmetic on samples and coefficients wraps: the decoder does the same,
/// so wrapped values still reconstruct exactly.
pub fn pc_block(
    input: &[i32],
    pc1: &mut [i32],
    num: usize,
    coefs: &mut [i16],
    numactive: usize,
    chanbits: usize,
    denshift: u32,
) {
    let chanshift: u32 = 32 - (chanbits as u32);
    let denhalf: i32 = 1 << (denshift - 1);
    let narrow = |value: i32| value.wrapping_shl(chanshift) >> chanshift;

    // just copy if numactive == 0
    if numactive == 0 {
        pc1.copy_from_slice(input);
        return;
    }

    pc1[0] = input[0];
    // 31 means first-order differences only
    let warmup = if numactive == 31 {
        num.saturating_sub(1)
    } else {
        numactive
    };
    for j in 1..=warmup {
        pc1[j] = narrow(input[j].wrapping_sub(input[j - 1]));
    }
    if numactive == 31 {
        return;
    }

    for j in numactive + 1..num {
        let top = input[j - numactive - 1];

        let mut sum1 = denhalf;
        for k in 0..numactive {
            sum1 = sum1
                .wrapping_sub(i32::from(coefs[k]).wrapping_mul(top.wrapping_sub(input[j - 1 - k])));
        }

        let mut del = narrow(input[j].wrapping_sub(top).wrapping_sub(sum1 >> denshift));
        pc1[j] = del;

        let direction = del.signum();
        if direction == 0 {
            continue;
        }
        for k in (0..numactive).rev() {
            let dd = top.wrapping_sub(input[j - 1 - k]);
            let sgn = dd.signum() * direction;
            coefs[k] = coefs[k].wrapping_sub(sgn as i16);
            let step = sgn.wrapping_mul(dd) >> denshift;
            del = del.wrapping_sub(((numactive - k) as i32).wrapping_mul(step));
            if del.signum() != direction {
                break;
            }
        }
    }
}
