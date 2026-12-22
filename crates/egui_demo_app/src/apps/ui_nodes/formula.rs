//! Widget formulas (lane A6): a `stat` may carry `"formula": "=PMT(rate/12, years*12, -amount)"`
//! over the labels of the reply's sliders and number fields.
//!
//! This is a deliberately tiny evaluator, not the JS formula engine. Decision:
//! the viewer redraws every frame and must re-evaluate on a slider drag without
//! a model call. The JS engine lives behind the docs worker (asynchronous,
//! fast-formula-parser, ~MBs) and does not exist in native builds, so a
//! synchronous call per frame is impractical; the subset a calculator needs
//! (arithmetic, comparisons, a dozen functions, four of them financial) is
//! ~300 lines and testable natively. JS (`src/docs/formula/expr.js`, through the
//! real engine) and this module implement the SAME rules and are held to the
//! shared golden file `pocagi/test/fixtures/ui_formula_cases.json`.
//!
//! Rules (also in `pocagi/src/docs/formula/expr_syntax.js`): at most 200 chars,
//! 120 tokens, nesting depth 8; numbers, `%`, `+ - * / ^`, comparisons,
//! parentheses, whitelisted functions, input names. No strings, cell
//! references, sheets, or volatile functions.

use super::model::Node;
use std::collections::HashMap;

pub const MAX_FORMULA_LEN: usize = 200;
pub const MAX_DEPTH: usize = 8;
pub const MAX_TOKENS: usize = 120;

/// (min, max) argument count of an allowed function.
fn arity(name: &str) -> Option<(usize, usize)> {
    Some(match name {
        "PMT" | "FV" | "PV" | "NPER" => (3, 5),
        "SUM" | "AVERAGE" | "MIN" | "MAX" => (1, 8),
        "ABS" | "SQRT" | "EXP" | "LN" => (1, 1),
        "ROUND" | "POWER" | "MOD" => (2, 2),
        "IF" => (3, 3),
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FormulaError {
    Div0,
    Num,
    Value,
}

impl FormulaError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Div0 => "#DIV/0!",
            Self::Num => "#NUM!",
            Self::Value => "#VALUE!",
        }
    }
    pub fn reason(self) -> &'static str {
        match self {
            Self::Div0 => "division by zero",
            Self::Num => "number out of range",
            Self::Value => "wrong kind of value",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Pct,
    Lt,
    Gt,
    Eq,
    Le,
    Ge,
    Ne,
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Name(String),
    Func(String),
    Op(Op),
    Open,
    Close,
    Comma,
}

fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    let b = src.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' => i += 1,
            b'0'..=b'9' | b'.' if c != b'.' || b.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                let mut j = i;
                while b.get(j).is_some_and(u8::is_ascii_digit) {
                    j += 1;
                }
                if b.get(j) == Some(&b'.') {
                    j += 1;
                    while b.get(j).is_some_and(u8::is_ascii_digit) {
                        j += 1;
                    }
                }
                let v: f64 = src[i..j].parse().map_err(|_| "bad number".to_owned())?;
                toks.push(Tok::Num(v));
                i = j;
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                let mut j = i + 1;
                while b
                    .get(j)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                {
                    j += 1;
                }
                let s = src[i..j].to_owned();
                let mut k = j;
                while b.get(k) == Some(&b' ') {
                    k += 1;
                }
                toks.push(if b.get(k) == Some(&b'(') {
                    Tok::Func(s)
                } else {
                    Tok::Name(s)
                });
                i = j;
            }
            b'<' | b'>' => {
                let next = b.get(i + 1).copied();
                let (op, w) = match (c, next) {
                    (b'<', Some(b'=')) => (Op::Le, 2),
                    (b'>', Some(b'=')) => (Op::Ge, 2),
                    (b'<', Some(b'>')) => (Op::Ne, 2),
                    (b'<', _) => (Op::Lt, 1),
                    _ => (Op::Gt, 1),
                };
                toks.push(Tok::Op(op));
                i += w;
            }
            b'=' => {
                toks.push(Tok::Op(Op::Eq));
                i += 1;
            }
            b'+' | b'-' | b'*' | b'/' | b'^' | b'%' => {
                toks.push(Tok::Op(match c {
                    b'+' => Op::Add,
                    b'-' => Op::Sub,
                    b'*' => Op::Mul,
                    b'/' => Op::Div,
                    b'^' => Op::Pow,
                    _ => Op::Pct,
                }));
                i += 1;
            }
            b'(' => {
                toks.push(Tok::Open);
                i += 1;
            }
            b')' => {
                toks.push(Tok::Close);
                i += 1;
            }
            b',' => {
                toks.push(Tok::Comma);
                i += 1;
            }
            _ => {
                let ch = src[i..].chars().next().unwrap_or('?');
                return Err(format!("unexpected character '{ch}'"));
            }
        }
    }
    if toks.len() > MAX_TOKENS {
        return Err("formula too long".into());
    }
    Ok(toks)
}

#[derive(Clone, Debug)]
pub enum Expr {
    Num(f64),
    /// Lower-case input name.
    Var(String),
    Neg(Box<Expr>),
    Pct(Box<Expr>),
    Bin(Op2, Box<Expr>, Box<Expr>),
    Call(&'static str, Vec<Expr>),
}

#[derive(Clone, Copy, Debug)]
pub struct Op2(Op);

/// A checked formula, ready to evaluate any number of times.
#[derive(Clone, Debug)]
pub struct Compiled(Expr);

struct Parser<'a> {
    toks: &'a [Tok],
    p: usize,
    depth: usize,
    names: &'a dyn Fn(&str) -> bool,
}

type PResult = Result<Expr, String>;

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.p)
    }
    fn peek_op(&self, set: &[Op]) -> Option<Op> {
        match self.peek() {
            Some(Tok::Op(o)) if set.contains(o) => Some(*o),
            _ => None,
        }
    }
    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err("formula nested too deeply".into())
        } else {
            Ok(())
        }
    }
    fn cmp(&mut self) -> PResult {
        let mut l = self.add()?;
        while let Some(o) = self.peek_op(&[Op::Lt, Op::Gt, Op::Eq, Op::Le, Op::Ge, Op::Ne]) {
            self.p += 1;
            let r = self.add()?;
            l = Expr::Bin(Op2(o), Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn add(&mut self) -> PResult {
        let mut l = self.mul()?;
        while let Some(o) = self.peek_op(&[Op::Add, Op::Sub]) {
            self.p += 1;
            let r = self.mul()?;
            l = Expr::Bin(Op2(o), Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn mul(&mut self) -> PResult {
        let mut l = self.pow()?;
        while let Some(o) = self.peek_op(&[Op::Mul, Op::Div]) {
            self.p += 1;
            let r = self.pow()?;
            l = Expr::Bin(Op2(o), Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn pow(&mut self) -> PResult {
        let mut l = self.unary()?;
        while let Some(o) = self.peek_op(&[Op::Pow]) {
            self.p += 1;
            let r = self.unary()?;
            l = Expr::Bin(Op2(o), Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn unary(&mut self) -> PResult {
        if let Some(o) = self.peek_op(&[Op::Sub, Op::Add]) {
            self.p += 1;
            self.enter()?;
            let e = self.unary()?;
            self.depth -= 1;
            return Ok(if o == Op::Sub { Expr::Neg(Box::new(e)) } else { e });
        }
        let mut e = self.atom()?;
        while self.peek_op(&[Op::Pct]).is_some() {
            self.p += 1;
            e = Expr::Pct(Box::new(e));
        }
        Ok(e)
    }
    fn atom(&mut self) -> PResult {
        let t = self.peek().cloned().ok_or("formula ends early")?;
        self.p += 1;
        match t {
            Tok::Num(v) => Ok(Expr::Num(v)),
            Tok::Name(s) => {
                let lower = s.to_ascii_lowercase();
                if (self.names)(&lower) {
                    Ok(Expr::Var(lower))
                } else {
                    Err(format!("unknown name {s}"))
                }
            }
            Tok::Open => {
                self.enter()?;
                let e = self.cmp()?;
                if self.peek() != Some(&Tok::Close) {
                    return Err("missing )".into());
                }
                self.p += 1;
                self.depth -= 1;
                Ok(e)
            }
            Tok::Func(s) => {
                let name = s.to_ascii_uppercase();
                let (lo, hi) = arity(&name).ok_or_else(|| format!("function {name} not allowed"))?;
                let name: &'static str = [
                    "PMT", "FV", "PV", "NPER", "SUM", "AVERAGE", "MIN", "MAX", "ABS", "SQRT",
                    "EXP", "LN", "ROUND", "POWER", "MOD", "IF",
                ]
                .into_iter()
                .find(|n| *n == name)
                .ok_or("function not allowed")?;
                if self.peek() != Some(&Tok::Open) {
                    return Err("missing (".into());
                }
                self.p += 1;
                self.enter()?;
                let mut args = Vec::new();
                if self.peek() != Some(&Tok::Close) {
                    loop {
                        args.push(self.cmp()?);
                        if self.peek() == Some(&Tok::Comma) {
                            self.p += 1;
                            continue;
                        }
                        break;
                    }
                }
                if self.peek() != Some(&Tok::Close) {
                    return Err("missing )".into());
                }
                self.p += 1;
                self.depth -= 1;
                if args.len() < lo || args.len() > hi {
                    return Err(format!("{name} takes {lo}..{hi} arguments"));
                }
                Ok(Expr::Call(name, args))
            }
            _ => Err("unexpected token".into()),
        }
    }
}

/// Check one formula against the declared (lower-case) input names.
pub fn compile(formula: &str, has_name: &dyn Fn(&str) -> bool) -> Result<Compiled, String> {
    let f = formula.trim();
    let src = f.strip_prefix('=').unwrap_or(f);
    if src.trim().is_empty() {
        return Err("empty formula".into());
    }
    if f.chars().count() > MAX_FORMULA_LEN {
        return Err("formula too long".into());
    }
    let toks = tokenize(src)?;
    let mut p = Parser {
        toks: &toks,
        p: 0,
        depth: 0,
        names: has_name,
    };
    let e = p.cmp()?;
    if p.p < toks.len() {
        return Err("unexpected token after the formula".into());
    }
    Ok(Compiled(e))
}

#[derive(Clone, Copy, Debug)]
enum V {
    N(f64),
    B(bool),
}

type R = Result<V, FormulaError>;

fn num(v: V) -> f64 {
    match v {
        V::N(n) => n,
        V::B(b) => f64::from(u8::from(b)),
    }
}

fn fin(x: f64) -> R {
    if x.is_finite() {
        Ok(V::N(x))
    } else {
        Err(FormulaError::Num)
    }
}

impl Compiled {
    /// Evaluate with `vars` (lower-case name -> value).
    pub fn eval(&self, vars: &HashMap<String, f64>) -> Result<f64, FormulaError> {
        match eval(&self.0, vars)? {
            V::N(n) if n.is_finite() => Ok(n),
            _ => Err(FormulaError::Value),
        }
    }
}

fn eval(e: &Expr, vars: &HashMap<String, f64>) -> R {
    match e {
        Expr::Num(v) => Ok(V::N(*v)),
        Expr::Var(n) => vars.get(n).map(|v| V::N(*v)).ok_or(FormulaError::Value),
        Expr::Neg(a) => fin(-num(eval(a, vars)?)),
        Expr::Pct(a) => fin(num(eval(a, vars)?) / 100.0),
        Expr::Bin(Op2(op), a, b) => {
            let (x, y) = (num(eval(a, vars)?), num(eval(b, vars)?));
            match op {
                Op::Add => fin(x + y),
                Op::Sub => fin(x - y),
                Op::Mul => fin(x * y),
                Op::Div => {
                    if y == 0.0 {
                        Err(FormulaError::Div0)
                    } else {
                        fin(x / y)
                    }
                }
                Op::Pow => fin(x.powf(y)),
                Op::Lt => Ok(V::B(x < y)),
                Op::Gt => Ok(V::B(x > y)),
                Op::Eq => Ok(V::B(x == y)),
                Op::Le => Ok(V::B(x <= y)),
                Op::Ge => Ok(V::B(x >= y)),
                Op::Ne => Ok(V::B(x != y)),
                Op::Pct => Err(FormulaError::Value),
            }
        }
        Expr::Call(name, args) => call(name, args, vars),
    }
}

fn call(name: &str, args: &[Expr], vars: &HashMap<String, f64>) -> R {
    if name == "IF" {
        let c = num(eval(&args[0], vars)?) != 0.0;
        return eval(&args[if c { 1 } else { 2 }], vars);
    }
    let a: Vec<f64> = args
        .iter()
        .map(|x| eval(x, vars).map(num))
        .collect::<Result<_, _>>()?;
    let opt = |i: usize| a.get(i).copied().unwrap_or(0.0);
    match name {
        "SUM" => fin(a.iter().sum()),
        "AVERAGE" => fin(a.iter().sum::<f64>() / a.len() as f64),
        "MIN" => fin(a.iter().copied().fold(f64::INFINITY, f64::min)),
        "MAX" => fin(a.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
        "ABS" => fin(a[0].abs()),
        "SQRT" if a[0] < 0.0 => Err(FormulaError::Num),
        "SQRT" => fin(a[0].sqrt()),
        "EXP" => fin(a[0].exp()),
        "LN" if a[0] <= 0.0 => Err(FormulaError::Num),
        "LN" => fin(a[0].ln()),
        "POWER" => fin(a[0].powf(a[1])),
        "ROUND" => {
            let k = 10f64.powi(a[1].trunc().clamp(-15.0, 15.0) as i32);
            fin((a[0] * k).round() / k)
        }
        "MOD" if a[1] == 0.0 => Err(FormulaError::Div0),
        "MOD" => fin(a[0] - a[1] * (a[0] / a[1]).floor()),
        "PMT" => {
            let (r, n, pv, fv, t) = (a[0], a[1], a[2], opt(3), opt(4));
            if n == 0.0 {
                return Err(FormulaError::Num);
            }
            if r == 0.0 {
                return fin(-(pv + fv) / n);
            }
            let g = (1.0 + r).powf(n);
            fin(-(r * (fv + pv * g)) / ((1.0 + r * t) * (g - 1.0)))
        }
        "FV" => {
            let (r, n, pmt, pv, t) = (a[0], a[1], a[2], opt(3), opt(4));
            if r == 0.0 {
                return fin(-(pv + pmt * n));
            }
            let g = (1.0 + r).powf(n);
            fin(-(pv * g + pmt * (1.0 + r * t) * (g - 1.0) / r))
        }
        "PV" => {
            let (r, n, pmt, fv, t) = (a[0], a[1], a[2], opt(3), opt(4));
            if r == 0.0 {
                return fin(-(fv + pmt * n));
            }
            let g = (1.0 + r).powf(n);
            fin(-(fv + pmt * (1.0 + r * t) * (g - 1.0) / r) / g)
        }
        "NPER" => {
            let (r, pmt, pv, fv, t) = (a[0], a[1], a[2], opt(3), opt(4));
            if r == 0.0 {
                if pmt == 0.0 {
                    return Err(FormulaError::Num);
                }
                return fin(-(pv + fv) / pmt);
            }
            let z = pmt * (1.0 + r * t) / r;
            let ratio = (z - fv) / (pv + z);
            if !(ratio > 0.0) || r <= -1.0 {
                return Err(FormulaError::Num);
            }
            fin(ratio.ln() / (1.0 + r).ln())
        }
        _ => Err(FormulaError::Value),
    }
}

/// `"Interest rate (%)"` -> `"interest_rate"`. ASCII only; empty when nothing usable.
pub fn slug_name(label: &str) -> String {
    let mut s = String::new();
    let mut gap = false;
    for ch in label.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            if gap && !s.is_empty() {
                s.push('_');
            }
            gap = false;
            s.push(ch);
        } else {
            gap = true;
        }
    }
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        s.insert(0, '_');
    }
    s
}

/// Slugs for input labels in document order: empty slugs are skipped (`None`),
/// a repeated slug gets `_2`, `_3`.
pub fn unique_names<'a>(labels: impl Iterator<Item = &'a str>) -> Vec<Option<String>> {
    let mut seen = std::collections::HashSet::new();
    labels
        .map(|l| {
            let base = slug_name(l);
            if base.is_empty() {
                return None;
            }
            let mut name = base.clone();
            let mut k = 2;
            while seen.contains(&name) {
                name = format!("{base}_{k}");
                k += 1;
            }
            seen.insert(name.clone());
            Some(name)
        })
        .collect()
}

/// Labels of every slider and number in document order (section children included).
pub fn input_labels(nodes: &[Node]) -> Vec<&str> {
    let mut out = Vec::new();
    for n in nodes {
        match n {
            Node::Slider { label, .. } | Node::Number { label, .. } => out.push(label.as_str()),
            Node::Section { children, .. } => out.extend(input_labels(children)),
            _ => {}
        }
    }
    out
}

/// Names declared by a node tree (for validation).
pub fn input_names(nodes: &[Node]) -> std::collections::HashSet<String> {
    unique_names(input_labels(nodes).into_iter())
        .into_iter()
        .flatten()
        .collect()
}

/// Short display for a computed number: at most 2 decimals, thousands separators.
pub fn format_value(v: f64) -> String {
    let neg = v < 0.0;
    let s = format!("{:.2}", v.abs());
    let s = s.trim_end_matches('0').trim_end_matches('.');
    let (int, frac) = s.split_once('.').map_or((s, ""), |(i, f)| (i, f));
    let mut out = String::new();
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if !frac.is_empty() {
        out.push('.');
        out.push_str(frac);
    }
    if neg && out.chars().any(|c| c != '0' && c.is_ascii_digit()) {
        out.insert(0, '-');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn run(expr: &str, vars: &HashMap<String, f64>) -> Result<Result<f64, FormulaError>, String> {
        let c = compile(expr, &|n| vars.contains_key(n))?;
        Ok(c.eval(vars))
    }

    fn fixtures() -> Vec<Value> {
        let text = crate::apps::ui_nodes::validate::fixture_text("ui_formula_cases.json");
        serde_json::from_str(&text).expect("formula fixtures parse")
    }

    #[test]
    fn every_golden_formula_case_matches_the_js_engine() {
        let cases = fixtures();
        assert!(cases.len() >= 50, "formula fixtures missing");
        let mut failures = Vec::new();
        for c in &cases {
            let expr = c["expr"].as_str().unwrap();
            let vars: HashMap<String, f64> = c["vars"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.to_lowercase(), v.as_f64().unwrap()))
                .collect();
            let got = run(expr, &vars);
            let bad = if let Some(want) = c.get("value").and_then(Value::as_f64) {
                !matches!(&got, Ok(Ok(v)) if (v - want).abs() <= 1e-9 * want.abs().max(1.0))
            } else if let Some(err) = c.get("error").and_then(Value::as_str) {
                !matches!(&got, Ok(Err(e)) if e.code() == err)
            } else {
                got.is_ok()
            };
            if bad {
                failures.push(format!("{expr:?}: got {got:?}, want {c}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn emi_is_what_excel_says() {
        let vars: HashMap<String, f64> = [("rate", 0.085), ("years", 20.0), ("amount", 5_000_000.0)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        let v = run("=PMT(rate/12, years*12, -amount)", &vars).unwrap().unwrap();
        assert!((v - 43391.16).abs() < 0.01, "{v}");
    }

    #[test]
    fn hostile_input_is_rejected_cheaply() {
        let none: HashMap<String, f64> = HashMap::new();
        for h in [
            "(".repeat(5000),
            "9".repeat(100_000),
            format!("SUM({}1)", "1,".repeat(5000)),
            "=NOW()".into(),
            "=A1".into(),
            "=\"a\"".into(),
            "=1+1\u{0}".into(),
            "=\u{e9}".into(),
        ] {
            assert!(compile(&h, &|n| none.contains_key(n)).is_err(), "{}", &h[..h.len().min(20)]);
        }
    }

    #[test]
    fn depth_cap_is_eight() {
        let none = |_: &str| false;
        assert!(compile("=((((((((1))))))))", &none).is_ok());
        assert!(compile("=(((((((((1)))))))))", &none).is_err());
    }

    #[test]
    fn slugs_match_js() {
        assert_eq!(slug_name("Interest rate (%)"), "interest_rate");
        assert_eq!(slug_name("3 kids"), "_3_kids");
        assert_eq!(slug_name("???"), "");
        let n = unique_names(["Rate", "???", "Rate"].into_iter());
        assert_eq!(n, vec![Some("rate".into()), None, Some("rate_2".into())]);
    }

    #[test]
    fn display_format() {
        assert_eq!(format_value(43391.1616), "43,391.16");
        assert_eq!(format_value(1_000_000.0), "1,000,000");
        assert_eq!(format_value(-1234.5), "-1,234.5");
        assert_eq!(format_value(0.004), "0");
        assert_eq!(format_value(-0.004), "0");
    }
}
