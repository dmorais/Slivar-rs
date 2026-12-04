//! Number formatting that matches what upstream slivar (Nim 1.6, C printf)
//! writes into text outputs.

/// C's `%.<precision>g`.
pub fn c_g(x: f64, precision: usize) -> String {
    if x.is_nan() {
        return if x.is_sign_negative() { "-nan".into() } else { "nan".into() };
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let p = precision.max(1);
    let sci = format!("{:.*e}", p - 1, x);
    let (mantissa, exp) = sci.split_once('e').expect("exponent form");
    let exp: i32 = exp.parse().expect("exponent");
    let strip = |t: &str| if t.contains('.') { t.trim_end_matches('0').trim_end_matches('.').to_string() } else { t.to_string() };
    if exp < -4 || exp >= p as i32 {
        format!("{}e{}{:02}", strip(mantissa), if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        let decimals = (p as i32 - 1 - exp).max(0) as usize;
        strip(&format!("{x:.decimals$}"))
    }
}

/// Nim's `$` for a float32: `%.16g` of the value widened to f64, with `.0`
/// appended when the result would otherwise read as an integer.
pub fn nim_float(v: f32) -> String {
    let x = f64::from(v);
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let mut text = c_g(x, 16);
    if !text.contains(['.', 'e']) {
        text.push_str(".0");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_g_matches_c() {
        assert_eq!(c_g(0.5, 6), "0.5");
        assert_eq!(c_g(0.545454545, 6), "0.545455");
        assert_eq!(c_g(100000.0, 6), "100000");
        assert_eq!(c_g(1000000.0, 6), "1e+06");
        assert_eq!(c_g(0.0001, 6), "0.0001");
        assert_eq!(c_g(0.00001234, 6), "1.234e-05");
        assert_eq!(c_g(123456789.0, 6), "1.23457e+08");
        assert_eq!(c_g(0.0, 6), "0");
        assert_eq!(c_g(1.0, 6), "1");
    }

    #[test]
    fn nim_float_matches_upstream_archives() {
        // Strings taken from long-alleles.txt written by upstream slivar 0.3.4.
        assert_eq!(nim_float(0.5), "0.5");
        assert_eq!(nim_float(20.0), "20.0");
        assert_eq!(nim_float(0.3), "0.300000011920929");
        assert_eq!(nim_float(0.0625), "0.0625");
        assert_eq!(nim_float(f32::NAN), "nan");
        assert_eq!(nim_float(-1.0), "-1.0");
        assert_eq!(nim_float(99.0), "99.0");
        assert_eq!(nim_float(0.0), "0.0");
        assert_eq!(nim_float(-0.0), "-0.0");
    }
}
