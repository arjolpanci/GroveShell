//! Small bounded expression grammar. Never evaluate shell or script input.
use super::{Hit, Kind, Target};

pub(super) fn answer(input: &str) -> Option<Hit> {
    let value = evaluate(input.trim())?;
    if !value.is_finite() {
        return None;
    }
    let display = if value == 0. {
        "0".into()
    } else if !(1e-8..1e14).contains(&value.abs()) {
        format!("{value:e}")
    } else {
        format!("{value:.10}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    };
    Some(Hit {
        kind: Kind::Command,
        title: display.clone(),
        subtitle: "Enter to copy".into(),
        score: f32::MAX,
        target: Target::Copy(display),
        icon_key: None,
    })
}

// Scale and offset into the dimension's base unit.
fn unit(name: &str) -> Option<(char, f64, f64)> {
    Some(match name.trim_start_matches('°') {
        "mm" => ('l', 0.001, 0.),
        "cm" => ('l', 0.01, 0.),
        "m" | "meters" => ('l', 1., 0.),
        "km" => ('l', 1000., 0.),
        "mi" | "miles" => ('l', 1609.344, 0.),
        "in" | "inches" => ('l', 0.0254, 0.),
        "ft" | "feet" => ('l', 0.3048, 0.),
        "kg" => ('w', 1., 0.),
        "g" => ('w', 0.001, 0.),
        "lb" | "lbs" => ('w', 0.45359237, 0.),
        "oz" => ('w', 0.028349523125, 0.),
        "c" | "celsius" => ('t', 1., 0.),
        "f" | "fahrenheit" => ('t', 5. / 9., -160. / 9.),
        _ => return None,
    })
}

fn evaluate(input: &str) -> Option<f64> {
    if input.len() > 256 {
        return None;
    }
    let input = input.to_lowercase();
    if let Some((lhs, rhs)) = input
        .split_once(" to ")
        .or_else(|| input.rsplit_once(" in "))
    {
        let i = lhs.find(|c: char| c.is_alphabetic() || c == '°')?;
        let (a, scale, bias) = unit(lhs[i..].trim())?;
        let (b, out, offset) = unit(rhs.trim())?;
        let n = lhs[..i].trim().parse::<f64>().ok()?;
        return (a == b).then_some((n * scale + bias - offset) / out);
    }
    let mut rest = input.trim_start_matches('=');
    let mut op = false;
    let n = expression(&mut rest, 0, &mut op)?;
    (rest.trim().is_empty() && (op || input.starts_with('='))).then_some(n)
}

fn expression(rest: &mut &str, min: u8, op: &mut bool) -> Option<f64> {
    *rest = rest.trim_start();
    let mut n = match rest.as_bytes().first()? {
        b'(' => {
            *rest = &rest[1..];
            let n = expression(rest, 0, op)?;
            *rest = rest.trim_start().strip_prefix(')')?;
            n
        }
        b'-' => {
            *rest = &rest[1..];
            -expression(rest, 3, op)?
        }
        _ => {
            let end = rest
                .bytes()
                .take_while(|c| c.is_ascii_digit() || *c == b'.')
                .count();
            let n = rest[..end].parse::<f64>().ok()?;
            *rest = &rest[end..];
            n
        }
    };
    loop {
        *rest = rest.trim_start();
        let Some(&symbol) = rest.as_bytes().first() else {
            break;
        };
        let prec = match symbol {
            b'+' | b'-' => 1,
            b'*' | b'/' => 2,
            b'^' => 3,
            _ => break,
        };
        if prec < min {
            break;
        }
        *op = true;
        *rest = &rest[1..];
        let rhs = expression(rest, prec + u8::from(symbol != b'^'), op)?;
        n = match symbol {
            b'+' => n + rhs,
            b'-' => n - rhs,
            b'*' => n * rhs,
            b'/' => n / rhs,
            _ => n.powf(rhs),
        };
        if !n.is_finite() {
            return None;
        }
    }
    Some(n)
}

#[test]
fn answers_are_copyable_and_fail_closed() {
    for (q, n) in [
        ("2*(3+4)^2", "98"),
        ("32 F to C", "0"),
        ("1in in cm", "2.54"),
        ("1 kg to g", "1000"),
        ("2^-2", "0.25"),
    ] {
        assert_eq!(answer(q).unwrap().target, Target::Copy(n.into()));
    }
    for q in [
        "1/0",
        "4 mi to kg",
        "123",
        "(4+3",
        "2*3junk",
        "C++",
        "2^^3",
        &"(".repeat(999),
    ] {
        assert!(answer(q).is_none());
    }
}
