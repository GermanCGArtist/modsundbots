//! Manhattan (Midtown) script lexer, parser, and interpreter.
//!
//! Ported from Java `dev.manhattan` (`Lexer`, `Parser`, `Interp`) so `SCRIPT` tasks and
//! inline scripts run natively on the Rust engine without needing a JVM client.

use anyhow::{Result, bail};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    List(Vec<Val>),
}

impl Val {
    pub fn truthy(&self) -> bool {
        match self {
            Val::Null => false,
            Val::Bool(b) => *b,
            Val::Num(n) => *n != 0.0,
            Val::Str(s) => !s.is_empty(),
            Val::List(v) => !v.is_empty(),
        }
    }

    pub fn as_str_repr(&self) -> String {
        match self {
            Val::Null => "null".into(),
            Val::Bool(b) => b.to_string(),
            Val::Num(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{}", *n as i64)
                } else {
                    n.to_string()
                }
            }
            Val::Str(s) => s.clone(),
            Val::List(v) => {
                let inner: Vec<String> = v.iter().map(Val::as_str_repr).collect();
                format!("[{}]", inner.join(", "))
            }
        }
    }
}

/// An engine action emitted by a Manhattan script builtin call.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptAction {
    pub name: String,
    pub args: Vec<Val>,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Semi,
    Eq,
    EqEq,
    Neq,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Bang,
    AndAnd,
    OrOr,
    Eof,
}

fn tokenize(src: &str) -> Result<Vec<Tok>> {
    let bytes: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // Line comments: // or #
        if c == '#' || (c == '/' && bytes.get(i + 1) == Some(&'/')) {
            while i < bytes.len() && bytes[i] != '\n' {
                i += 1;
            }
            continue;
        }
        match c {
            '(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            '{' => {
                out.push(Tok::LBrace);
                i += 1;
            }
            '}' => {
                out.push(Tok::RBrace);
                i += 1;
            }
            '[' => {
                out.push(Tok::LBracket);
                i += 1;
            }
            ']' => {
                out.push(Tok::RBracket);
                i += 1;
            }
            ',' => {
                out.push(Tok::Comma);
                i += 1;
            }
            ';' => {
                out.push(Tok::Semi);
                i += 1;
            }
            '+' => {
                out.push(Tok::Plus);
                i += 1;
            }
            '-' => {
                out.push(Tok::Minus);
                i += 1;
            }
            '*' => {
                out.push(Tok::Star);
                i += 1;
            }
            '/' => {
                out.push(Tok::Slash);
                i += 1;
            }
            '=' => {
                if bytes.get(i + 1) == Some(&'=') {
                    out.push(Tok::EqEq);
                    i += 2;
                } else {
                    out.push(Tok::Eq);
                    i += 1;
                }
            }
            '!' => {
                if bytes.get(i + 1) == Some(&'=') {
                    out.push(Tok::Neq);
                    i += 2;
                } else {
                    out.push(Tok::Bang);
                    i += 1;
                }
            }
            '<' => {
                if bytes.get(i + 1) == Some(&'=') {
                    out.push(Tok::Le);
                    i += 2;
                } else {
                    out.push(Tok::Lt);
                    i += 1;
                }
            }
            '>' => {
                if bytes.get(i + 1) == Some(&'=') {
                    out.push(Tok::Ge);
                    i += 2;
                } else {
                    out.push(Tok::Gt);
                    i += 1;
                }
            }
            '&' if bytes.get(i + 1) == Some(&'&') => {
                out.push(Tok::AndAnd);
                i += 2;
            }
            '|' if bytes.get(i + 1) == Some(&'|') => {
                out.push(Tok::OrOr);
                i += 2;
            }
            '"' | '\'' => {
                let q = c;
                i += 1;
                let mut s = String::new();
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == '\\' && i + 1 < bytes.len() {
                        i += 1;
                        let esc = match bytes[i] {
                            'n' => '\n',
                            't' => '\t',
                            other => other,
                        };
                        s.push(esc);
                    } else {
                        s.push(bytes[i]);
                    }
                    i += 1;
                }
                if i >= bytes.len() {
                    bail!("unterminated string literal");
                }
                i += 1;
                out.push(Tok::Str(s));
            }
            d if d.is_ascii_digit() => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == '.') {
                    i += 1;
                }
                let text: String = bytes[start..i].iter().collect();
                let n: f64 = text.parse()?;
                out.push(Tok::Num(n));
            }
            a if a.is_ascii_alphabetic() || a == '_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == '_') {
                    i += 1;
                }
                let text: String = bytes[start..i].iter().collect();
                out.push(Tok::Ident(text));
            }
            other => bail!("unexpected character '{other}' in script"),
        }
    }
    out.push(Tok::Eof);
    Ok(out)
}

#[derive(Debug, Clone)]
enum Expr {
    Lit(Val),
    Var(String),
    List(Vec<Expr>),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Bin(String, Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
}

#[derive(Debug, Clone)]
enum Stmt {
    Assign(String, Expr),
    Expr(Expr),
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    While(Expr, Vec<Stmt>),
    Def(String, Vec<String>, Vec<Stmt>),
    Return(Option<Expr>),
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Tok {
        self.toks.get(self.pos).unwrap_or(&Tok::Eof)
    }

    fn bump(&mut self) -> Tok {
        let t = self.peek().clone();
        if self.pos < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    fn eat_semi(&mut self) {
        while matches!(self.peek(), Tok::Semi) {
            self.bump();
        }
    }

    fn expect(&mut self, want: Tok) -> Result<()> {
        let got = self.bump();
        if got != want {
            bail!("expected {want:?}, got {got:?}");
        }
        Ok(())
    }

    fn parse_program(&mut self) -> Result<Vec<Stmt>> {
        let mut stmts = Vec::new();
        self.eat_semi();
        while !matches!(self.peek(), Tok::Eof) {
            stmts.push(self.parse_stmt()?);
            self.eat_semi();
        }
        Ok(stmts)
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>> {
        self.expect(Tok::LBrace)?;
        let mut stmts = Vec::new();
        self.eat_semi();
        while !matches!(self.peek(), Tok::RBrace | Tok::Eof) {
            stmts.push(self.parse_stmt()?);
            self.eat_semi();
        }
        self.expect(Tok::RBrace)?;
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<Stmt> {
        match self.peek().clone() {
            Tok::Ident(ref k) if k == "if" => {
                self.bump();
                let cond = self.parse_expr()?;
                let then_b = self.parse_block()?;
                let else_b = if matches!(self.peek(), Tok::Ident(k) if k == "else") {
                    self.bump();
                    self.parse_block()?
                } else {
                    Vec::new()
                };
                Ok(Stmt::If(cond, then_b, else_b))
            }
            Tok::Ident(ref k) if k == "while" => {
                self.bump();
                let cond = self.parse_expr()?;
                let body = self.parse_block()?;
                Ok(Stmt::While(cond, body))
            }
            Tok::Ident(ref k) if k == "def" || k == "fn" => {
                self.bump();
                let Tok::Ident(name) = self.bump() else {
                    bail!("expected function name");
                };
                self.expect(Tok::LParen)?;
                let mut params = Vec::new();
                while !matches!(self.peek(), Tok::RParen | Tok::Eof) {
                    let Tok::Ident(p) = self.bump() else {
                        bail!("expected parameter name");
                    };
                    params.push(p);
                    if matches!(self.peek(), Tok::Comma) {
                        self.bump();
                    }
                }
                self.expect(Tok::RParen)?;
                let body = self.parse_block()?;
                Ok(Stmt::Def(name, params, body))
            }
            Tok::Ident(ref k) if k == "return" => {
                self.bump();
                if matches!(self.peek(), Tok::Semi | Tok::RBrace | Tok::Eof) {
                    Ok(Stmt::Return(None))
                } else {
                    Ok(Stmt::Return(Some(self.parse_expr()?)))
                }
            }
            Tok::Ident(ref k) if k == "let" || k == "var" => {
                self.bump();
                let Tok::Ident(name) = self.bump() else {
                    bail!("expected variable name");
                };
                self.expect(Tok::Eq)?;
                let expr = self.parse_expr()?;
                Ok(Stmt::Assign(name, expr))
            }
            Tok::Ident(name) if matches!(self.toks.get(self.pos + 1), Some(Tok::Eq)) => {
                self.bump();
                self.bump();
                let expr = self.parse_expr()?;
                Ok(Stmt::Assign(name, expr))
            }
            _ => Ok(Stmt::Expr(self.parse_expr()?)),
        }
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_and()?;
        while matches!(self.peek(), Tok::OrOr) {
            self.bump();
            let rhs = self.parse_and()?;
            lhs = Expr::Bin("||".into(), Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_cmp()?;
        while matches!(self.peek(), Tok::AndAnd) {
            self.bump();
            let rhs = self.parse_cmp()?;
            lhs = Expr::Bin("&&".into(), Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_cmp(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek() {
                Tok::EqEq => "==",
                Tok::Neq => "!=",
                Tok::Lt => "<",
                Tok::Le => "<=",
                Tok::Gt => ">",
                Tok::Ge => ">=",
                _ => break,
            };
            self.bump();
            let rhs = self.parse_add()?;
            lhs = Expr::Bin(op.into(), Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => "+",
                Tok::Minus => "-",
                _ => break,
            };
            self.bump();
            let rhs = self.parse_mul()?;
            lhs = Expr::Bin(op.into(), Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Tok::Star => "*",
                Tok::Slash => "/",
                _ => break,
            };
            self.bump();
            let rhs = self.parse_unary()?;
            lhs = Expr::Bin(op.into(), Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        match self.peek() {
            Tok::Minus => {
                self.bump();
                Ok(Expr::Neg(Box::new(self.parse_unary()?)))
            }
            Tok::Bang => {
                self.bump();
                Ok(Expr::Not(Box::new(self.parse_unary()?)))
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        match self.bump() {
            Tok::Num(n) => Ok(Expr::Lit(Val::Num(n))),
            Tok::Str(s) => Ok(Expr::Lit(Val::Str(s))),
            Tok::Ident(s) if s == "true" => Ok(Expr::Lit(Val::Bool(true))),
            Tok::Ident(s) if s == "false" => Ok(Expr::Lit(Val::Bool(false))),
            Tok::Ident(s) if s == "null" => Ok(Expr::Lit(Val::Null)),
            Tok::Ident(name) => {
                if matches!(self.peek(), Tok::LParen) {
                    self.bump();
                    let mut args = Vec::new();
                    while !matches!(self.peek(), Tok::RParen | Tok::Eof) {
                        args.push(self.parse_expr()?);
                        if matches!(self.peek(), Tok::Comma) {
                            self.bump();
                        }
                    }
                    self.expect(Tok::RParen)?;
                    Ok(Expr::Call(name, args))
                } else {
                    Ok(Expr::Var(name))
                }
            }
            Tok::LBracket => {
                let mut items = Vec::new();
                while !matches!(self.peek(), Tok::RBracket | Tok::Eof) {
                    items.push(self.parse_expr()?);
                    if matches!(self.peek(), Tok::Comma) {
                        self.bump();
                    }
                }
                self.expect(Tok::RBracket)?;
                Ok(Expr::List(items))
            }
            Tok::LParen => {
                let e = self.parse_expr()?;
                self.expect(Tok::RParen)?;
                Ok(e)
            }
            other => bail!("unexpected token {other:?} in expression"),
        }
    }
}

/// Evaluate a Midtown script and return the ordered list of emitted engine actions.
pub fn run_script(src: &str) -> Result<Vec<ScriptAction>> {
    let toks = tokenize(src)?;
    let mut parser = Parser { toks, pos: 0 };
    let stmts = parser.parse_program()?;

    struct Interp {
        env: HashMap<String, Val>,
        fns: HashMap<String, (Vec<String>, Vec<Stmt>)>,
        actions: Vec<ScriptAction>,
        steps: u32,
    }

    impl Interp {
        fn exec_block(&mut self, stmts: &[Stmt]) -> Result<Option<Val>> {
            for s in stmts {
                self.steps += 1;
                if self.steps > 200_000 {
                    bail!("script statement limit exceeded");
                }
                match s {
                    Stmt::Assign(name, expr) => {
                        let v = self.eval(expr)?;
                        self.env.insert(name.clone(), v);
                    }
                    Stmt::Expr(expr) => {
                        self.eval(expr)?;
                    }
                    Stmt::If(cond, then_b, else_b) => {
                        let c = self.eval(cond)?;
                        let ret = if c.truthy() {
                            self.exec_block(then_b)?
                        } else {
                            self.exec_block(else_b)?
                        };
                        if ret.is_some() {
                            return Ok(ret);
                        }
                    }
                    Stmt::While(cond, body) => {
                        while self.eval(cond)?.truthy() {
                            let ret = self.exec_block(body)?;
                            if ret.is_some() {
                                return Ok(ret);
                            }
                        }
                    }
                    Stmt::Def(name, params, body) => {
                        self.fns
                            .insert(name.clone(), (params.clone(), body.clone()));
                    }
                    Stmt::Return(expr) => {
                        let v = match expr {
                            Some(e) => self.eval(e)?,
                            None => Val::Null,
                        };
                        return Ok(Some(v));
                    }
                }
            }
            Ok(None)
        }

        fn eval(&mut self, expr: &Expr) -> Result<Val> {
            match expr {
                Expr::Lit(v) => Ok(v.clone()),
                Expr::Var(name) => Ok(self.env.get(name).cloned().unwrap_or(Val::Null)),
                Expr::List(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for it in items {
                        out.push(self.eval(it)?);
                    }
                    Ok(Val::List(out))
                }
                Expr::Neg(e) => match self.eval(e)? {
                    Val::Num(n) => Ok(Val::Num(-n)),
                    other => bail!("cannot negate {other:?}"),
                },
                Expr::Not(e) => Ok(Val::Bool(!self.eval(e)?.truthy())),
                Expr::Bin(op, a, b) => {
                    let lv = self.eval(a)?;
                    let rv = self.eval(b)?;
                    match op.as_str() {
                        "+" => match (&lv, &rv) {
                            (Val::Num(x), Val::Num(y)) => Ok(Val::Num(x + y)),
                            _ => Ok(Val::Str(format!(
                                "{}{}",
                                lv.as_str_repr(),
                                rv.as_str_repr()
                            ))),
                        },
                        "-" => match (lv, rv) {
                            (Val::Num(x), Val::Num(y)) => Ok(Val::Num(x - y)),
                            _ => bail!("'-' expects numbers"),
                        },
                        "*" => match (lv, rv) {
                            (Val::Num(x), Val::Num(y)) => Ok(Val::Num(x * y)),
                            _ => bail!("'*' expects numbers"),
                        },
                        "/" => match (lv, rv) {
                            (Val::Num(x), Val::Num(y)) if y != 0.0 => Ok(Val::Num(x / y)),
                            _ => bail!("'/' expects non-zero numeric divisor"),
                        },
                        "==" => Ok(Val::Bool(lv == rv)),
                        "!=" => Ok(Val::Bool(lv != rv)),
                        "<" => match (lv, rv) {
                            (Val::Num(x), Val::Num(y)) => Ok(Val::Bool(x < y)),
                            _ => bail!("'<' expects numbers"),
                        },
                        "<=" => match (lv, rv) {
                            (Val::Num(x), Val::Num(y)) => Ok(Val::Bool(x <= y)),
                            _ => bail!("'<=' expects numbers"),
                        },
                        ">" => match (lv, rv) {
                            (Val::Num(x), Val::Num(y)) => Ok(Val::Bool(x > y)),
                            _ => bail!("'>' expects numbers"),
                        },
                        ">=" => match (lv, rv) {
                            (Val::Num(x), Val::Num(y)) => Ok(Val::Bool(x >= y)),
                            _ => bail!("'>=' expects numbers"),
                        },
                        "&&" => Ok(Val::Bool(lv.truthy() && rv.truthy())),
                        "||" => Ok(Val::Bool(lv.truthy() || rv.truthy())),
                        other => bail!("unknown operator {other}"),
                    }
                }
                Expr::Call(name, arg_exprs) => {
                    let mut args = Vec::with_capacity(arg_exprs.len());
                    for ae in arg_exprs {
                        args.push(self.eval(ae)?);
                    }
                    if let Some((params, body)) = self.fns.get(name).cloned() {
                        let saved = self.env.clone();
                        for (p, v) in params.iter().zip(args.into_iter()) {
                            self.env.insert(p.clone(), v);
                        }
                        let ret = self.exec_block(&body)?.unwrap_or(Val::Null);
                        self.env = saved;
                        return Ok(ret);
                    }
                    self.actions.push(ScriptAction {
                        name: name.clone(),
                        args,
                    });
                    Ok(Val::Null)
                }
            }
        }
    }

    let mut interp = Interp {
        env: HashMap::new(),
        fns: HashMap::new(),
        actions: Vec::new(),
        steps: 0,
    };
    interp.exec_block(&stmts)?;
    Ok(interp.actions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_control_flow_functions_and_emits_actions() {
        let src = r#"
            # test script
            def dig_strip(x) {
                clear_area(x, 64, 0, x + 3, 66, 3);
            }
            let i = 0;
            while i < 2 {
                dig_strip(i * 4);
                i = i + 1;
            }
            if true {
                dump();
            }
        "#;
        let actions = run_script(src).unwrap();
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[0].name, "clear_area");
        assert_eq!(actions[0].args[0], Val::Num(0.0));
        assert_eq!(actions[1].args[0], Val::Num(4.0));
        assert_eq!(actions[2].name, "dump");
    }
}
