//! The published formula subset of D2: reading a workbook, inserting rows and recalculating.
use std::{cmp::Ordering, collections::BTreeMap, rc::Rc};

pub(super) const MAX_ROW: i32 = 400;
const MAX_COL: i32 = 52;
pub(super) const MAX_SHEETS: usize = 12;
pub(super) const MAX_CELLS: usize = 8_000;
pub(super) const MAX_TEXT: usize = 2_000;
pub(super) const MAX_DEPTH: usize = 32;
pub(super) const MAX_READS: usize = 4_000_000;
/// Inserted rows may push a valid workbook a little past the published limits.
const SPARE_ROWS: i32 = 20;
const SPARE_READS: usize = 500_000;

// ---------------------------------------------------------------- numbers

/// The one error value of the format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Bad;

/// An exact fraction in lowest terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Num {
    n: i128,
    d: i128,
}

const NUM_LIMIT: i128 = 1_000_000_000_000_000_000;

fn gcd(a: i128, b: i128) -> i128 {
    if let (Ok(mut a), Ok(mut b)) = (u64::try_from(a), u64::try_from(b)) {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        return i128::from(a);
    }
    let (mut a, mut b) = (a, b);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

impl Num {
    const ZERO: Self = Self { n: 0, d: 1 };

    pub(super) fn new(n: i128, d: i128) -> Result<Self, Bad> {
        if d == 0 {
            return Err(Bad);
        }
        let g = if d == 1 { 1 } else { gcd(n.abs(), d.abs()) };
        let g = if d < 0 { -g } else { g };
        let (n, d) = (n / g, d / g);
        if n.abs() > NUM_LIMIT || d > NUM_LIMIT {
            return Err(Bad);
        }
        Ok(Self { n, d })
    }
    pub(super) fn whole(n: i64) -> Self {
        Self { n: n.into(), d: 1 }
    }
    fn add(self, o: Self) -> Result<Self, Bad> {
        if self.d == o.d {
            return Self::new(self.n + o.n, self.d);
        }
        Self::new(self.n * o.d + o.n * self.d, self.d * o.d)
    }
    fn mul(self, o: Self) -> Result<Self, Bad> {
        Self::new(self.n * o.n, self.d * o.d)
    }
    pub(super) fn div(self, o: Self) -> Result<Self, Bad> {
        Self::new(self.n * o.d, self.d * o.n)
    }
    fn neg(self) -> Self {
        Self {
            n: -self.n,
            d: self.d,
        }
    }
    fn cmp(self, o: Self) -> Ordering {
        (self.n * o.d).cmp(&(o.n * self.d))
    }
    fn int(self) -> Option<i64> {
        (self.d == 1).then(|| i64::try_from(self.n).ok()).flatten()
    }
    /// The value in hundredths, when it is a whole number of them and of sane size.
    pub(super) fn hundredths(self) -> Option<i64> {
        let v = self.mul(Self::whole(100)).ok()?.int()?;
        (v.abs() <= 1_000_000_000_000).then_some(v)
    }
    fn round(self, places: i64, mode: &str) -> Result<Self, Bad> {
        if !(-9..=9).contains(&places) {
            return Err(Bad);
        }
        let scale = Self::whole(10_i64.pow(places.unsigned_abs() as u32));
        let x = if places < 0 {
            self.div(scale)?
        } else {
            self.mul(scale)?
        };
        let m = x.n.abs();
        let m = match mode {
            "ROUND" => (2 * m + x.d) / (2 * x.d),
            "ROUNDUP" => (m + x.d - 1) / x.d,
            _ => m / x.d,
        };
        let q = Self::new(m * x.n.signum(), 1)?;
        if places < 0 {
            q.mul(scale)
        } else {
            q.div(scale)
        }
    }
    pub(super) fn text(self) -> Result<String, Bad> {
        let mut scale = 1_i128;
        for places in 0..=18 {
            if scale % self.d == 0 {
                let m = self.n.abs() * (scale / self.d);
                let sign = if self.n < 0 { "-" } else { "" };
                return Ok(if places == 0 {
                    format!("{sign}{m}")
                } else {
                    format!("{sign}{}.{:0places$}", m / scale, m % scale)
                });
            }
            scale *= 10;
        }
        Err(Bad)
    }
}

fn parse_number(s: &str) -> Option<Num> {
    let (negative, body) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    let (whole, part) = match body.split_once('.') {
        Some((a, b)) if !b.is_empty() => (a, b),
        Some(_) => return None,
        None => (body, ""),
    };
    let digits = format!("{whole}{part}");
    if whole.is_empty() || digits.len() > 15 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i128 = digits.parse().ok()?;
    Num::new(
        if negative { -n } else { n },
        10_i128.pow(part.len() as u32),
    )
    .ok()
}

// ---------------------------------------------------------------- formulas

#[derive(Clone, Debug)]
pub(super) enum Val {
    Blank,
    Num(Num),
    Text(Rc<str>),
    Bool(bool),
}
pub(super) type Cell = Result<Val, Bad>;

impl Val {
    pub(super) fn text(s: &str) -> Self {
        Self::Text(s.into())
    }
    /// How a cell's plain content is read.
    pub(super) fn content(s: &str) -> Self {
        if s.is_empty() {
            Self::Blank
        } else if let Some(rest) = s.strip_prefix('\'') {
            Self::text(rest)
        } else if let Some(n) = parse_number(s) {
            Self::Num(n)
        } else if s.eq_ignore_ascii_case("TRUE") {
            Self::Bool(true)
        } else if s.eq_ignore_ascii_case("FALSE") {
            Self::Bool(false)
        } else {
            Self::text(s)
        }
    }
    fn num(&self) -> Result<Num, Bad> {
        match self {
            Self::Blank => Ok(Num::ZERO),
            Self::Num(n) => Ok(*n),
            Self::Bool(b) => Ok(Num::whole(i64::from(*b))),
            Self::Text(_) => Err(Bad),
        }
    }
    fn truth(&self) -> Result<bool, Bad> {
        self.num().map(|n| n.n != 0)
    }
    fn show(&self) -> Result<String, Bad> {
        Ok(match self {
            Self::Blank => String::new(),
            Self::Num(n) => n.text()?,
            Self::Text(s) => s.to_string(),
            Self::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        })
    }
    /// None for two different kinds.
    fn compare(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Blank, Self::Blank) => Some(Ordering::Equal),
            (Self::Blank, Self::Num(b)) => Some(Num::ZERO.cmp(*b)),
            (Self::Blank, Self::Text(b)) => Some("".cmp(b)),
            (Self::Blank, Self::Bool(b)) => Some(false.cmp(b)),
            (_, Self::Blank) => other.compare(self).map(Ordering::reverse),
            (Self::Num(a), Self::Num(b)) => Some(a.cmp(*b)),
            (Self::Bool(a), Self::Bool(b)) => Some(a.cmp(b)),
            (Self::Text(a), Self::Text(b)) => {
                let fold = |s: &Rc<str>| s.to_ascii_uppercase();
                Some(if a.eq_ignore_ascii_case(b) {
                    Ordering::Equal
                } else {
                    fold(a).cmp(&fold(b))
                })
            }
            _ => None,
        }
    }
    pub(super) fn same(&self, other: &Self) -> bool {
        self.compare(other) == Some(Ordering::Equal)
    }
}

/// A cell or range. `fixed` marks rows written with `$`.
#[derive(Clone, Copy, Debug)]
struct Area {
    sheet: usize,
    rows: [i32; 2],
    cols: [i32; 2],
    fixed: [bool; 2],
    single: bool,
}

#[derive(Clone, Copy, Debug)]
struct Rect {
    sheet: usize,
    row: i32,
    col: i32,
    height: i32,
    width: i32,
}

impl Area {
    fn rect(&self) -> Result<Rect, Bad> {
        let (a, b) = (
            self.rows[0].min(self.rows[1]),
            self.rows[0].max(self.rows[1]),
        );
        let (c, d) = (
            self.cols[0].min(self.cols[1]),
            self.cols[0].max(self.cols[1]),
        );
        if a < 1 || b > MAX_ROW + SPARE_ROWS {
            return Err(Bad);
        }
        Ok(Rect {
            sheet: self.sheet,
            row: a,
            col: c,
            height: b - a + 1,
            width: d - c + 1,
        })
    }
}

impl Rect {
    fn len(&self) -> usize {
        (self.height * self.width) as usize
    }
    fn nth(&self, i: usize) -> (i32, i32) {
        let i = i as i32;
        (self.row + i / self.width, self.col + i % self.width)
    }
    fn shape(&self) -> (i32, i32) {
        (self.height, self.width)
    }
}

#[derive(Clone, Debug)]
enum Expr {
    Val(Val),
    Bad,
    Area(Area),
    /// True when the number of minus signs is odd.
    Sign(bool, Box<Expr>),
    Percent(Box<Expr>),
    /// Operators of one strength, applied from left to right without deep nesting.
    Chain(Box<Expr>, Vec<(&'static str, Expr)>),
    Call(&'static str, Vec<Expr>),
}

impl Expr {
    fn areas(&mut self, f: &mut impl FnMut(&mut Area)) {
        match self {
            Self::Val(_) | Self::Bad => (),
            Self::Area(a) => f(a),
            Self::Sign(_, e) | Self::Percent(e) => e.areas(f),
            Self::Chain(first, rest) => {
                first.areas(f);
                rest.iter_mut().for_each(|(_, e)| e.areas(f));
            }
            Self::Call(_, args) => args.iter_mut().for_each(|e| e.areas(f)),
        }
    }
    fn rects(&self, out: &mut Vec<Rect>) {
        match self {
            Self::Val(_) | Self::Bad => (),
            Self::Area(a) => out.extend(a.rect().ok()),
            Self::Sign(_, e) | Self::Percent(e) => e.rects(out),
            Self::Chain(first, rest) => {
                first.rects(out);
                rest.iter().for_each(|(_, e)| e.rects(out));
            }
            Self::Call(_, args) => args.iter().for_each(|e| e.rects(out)),
        }
    }
}

const ANY: usize = usize::MAX;
/// Name, fewest and most arguments.
const FUNCTIONS: [(&str, usize, usize); 20] = [
    ("SUM", 1, ANY),
    ("MIN", 1, ANY),
    ("MAX", 1, ANY),
    ("SUMPRODUCT", 1, ANY),
    ("SUMIF", 2, 3),
    ("SUMIFS", 3, ANY),
    ("COUNTIF", 2, 2),
    ("COUNTIFS", 2, ANY),
    ("ROUND", 2, 2),
    ("ROUNDUP", 2, 2),
    ("ROUNDDOWN", 2, 2),
    ("INT", 1, 1),
    ("ABS", 1, 1),
    ("IF", 2, 3),
    ("IFERROR", 2, 2),
    ("AND", 1, ANY),
    ("OR", 1, ANY),
    ("NOT", 1, 1),
    ("INDEX", 2, 3),
    ("MATCH", 2, 3),
];
const OPERATORS: [&[&str]; 4] = [
    &["<=", ">=", "<>", "=", "<", ">"],
    &["&"],
    &["+", "-"],
    &["*", "/"],
];

/// Column, row, and whether the row has a `$`.
fn address(s: &str) -> Option<(i32, i32, bool)> {
    let s = s.strip_prefix('$').unwrap_or(s);
    let letters = s.bytes().take_while(u8::is_ascii_alphabetic).count();
    let (col, row) = s.split_at(letters);
    let (fixed, row) = match row.strip_prefix('$') {
        Some(row) => (true, row),
        None => (false, row),
    };
    if !(1..=3).contains(&letters)
        || !(1..=6).contains(&row.len())
        || !row.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let col = col.bytes().fold(0, |n, b| {
        n * 26 + i32::from(b.to_ascii_uppercase() - b'A') + 1
    });
    Some((col, row.parse().ok()?, fixed))
}

fn in_limits(col: i32, row: i32) -> bool {
    (1..=MAX_COL).contains(&col) && (1..=MAX_ROW).contains(&row)
}

struct Parser<'a> {
    rest: &'a str,
    sheets: &'a [String],
    home: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn formula(text: &'a str, sheets: &'a [String], home: usize) -> Expr {
        let mut p = Self {
            rest: text,
            sheets,
            home,
            depth: 0,
        };
        match p.chain(0) {
            Some(e) if p.rest.trim_start().is_empty() => e,
            _ => Expr::Bad,
        }
    }
    fn eat(&mut self, token: &str) -> bool {
        let rest = self.rest.trim_start();
        let found = rest.strip_prefix(token);
        self.rest = found.unwrap_or(rest);
        found.is_some()
    }
    fn chain(&mut self, level: usize) -> Option<Expr> {
        let Some(operators) = OPERATORS.get(level) else {
            return self.signed();
        };
        let first = self.chain(level + 1)?;
        let mut rest = Vec::new();
        while let Some(op) = operators.iter().find(|op| self.eat(op)) {
            rest.push((*op, self.chain(level + 1)?));
        }
        Some(if rest.is_empty() {
            first
        } else {
            Expr::Chain(Box::new(first), rest)
        })
    }
    fn signed(&mut self) -> Option<Expr> {
        let (mut minus, mut odd) = (false, false);
        loop {
            if self.eat("-") {
                minus = true;
                odd = !odd;
            } else if !self.eat("+") {
                break;
            }
        }
        let mut e = self.primary()?;
        if self.eat("%") {
            e = Expr::Percent(Box::new(e));
        }
        Some(if minus {
            Expr::Sign(odd, Box::new(e))
        } else {
            e
        })
    }
    fn take(&mut self, keep: impl Fn(char) -> bool) -> &'a str {
        let end = self.rest.find(|c| !keep(c)).unwrap_or(self.rest.len());
        let (word, rest) = self.rest.split_at(end);
        self.rest = rest;
        word
    }
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        self.depth += 1;
        let out = if self.depth > MAX_DEPTH {
            None
        } else {
            f(self)
        };
        self.depth -= 1;
        out
    }
    fn primary(&mut self) -> Option<Expr> {
        if self.eat("(") {
            let e = self.nested(|p| p.chain(0))?;
            return self.eat(")").then_some(e);
        }
        if self.eat("\"") {
            let mut text = String::new();
            loop {
                text.push_str(self.take(|c| c != '"'));
                self.rest = self.rest.strip_prefix('"')?;
                match self.rest.strip_prefix('"') {
                    Some(rest) => {
                        text.push('"');
                        self.rest = rest;
                    }
                    None => return Some(Expr::Val(Val::text(&text))),
                }
            }
        }
        if self.eat("'") {
            let sheet = self.take(|c| c != '\'');
            self.rest = self.rest.strip_prefix("'!")?;
            return self.area(Some(sheet));
        }
        if self.rest.starts_with(|c: char| c.is_ascii_digit()) {
            let digits = self.take(|c| c.is_ascii_digit() || c == '.');
            return parse_number(digits).map(|n| Expr::Val(Val::Num(n)));
        }
        let start = self.rest;
        let word = self.take(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.'));
        if word.is_empty() {
            return None;
        }
        if let Some(rest) = self.rest.strip_prefix('!') {
            self.rest = rest;
            return self.area(Some(word));
        }
        if self.eat("(") {
            return self.call(word);
        }
        if address(word).is_some() {
            self.rest = start;
            return self.area(None);
        }
        Some(match word.to_ascii_uppercase().as_str() {
            "TRUE" => Expr::Val(Val::Bool(true)),
            "FALSE" => Expr::Val(Val::Bool(false)),
            _ => Expr::Bad,
        })
    }
    fn call(&mut self, name: &str) -> Option<Expr> {
        let mut args = Vec::new();
        if !self.eat(")") {
            loop {
                args.push(self.nested(|p| p.chain(0))?);
                if self.eat(")") {
                    break;
                }
                if !self.eat(",") {
                    return None;
                }
            }
        }
        Some(
            match FUNCTIONS.iter().find(|f| f.0.eq_ignore_ascii_case(name)) {
                Some((name, least, most)) if (*least..=*most).contains(&args.len()) => {
                    Expr::Call(name, args)
                }
                _ => Expr::Bad,
            },
        )
    }
    fn area(&mut self, sheet: Option<&str>) -> Option<Expr> {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '$';
        let first = address(self.take(word))?;
        let single = !self.eat(":");
        let last = if single {
            first
        } else {
            self.rest = self.rest.trim_start();
            address(self.take(word))?
        };
        let sheet = match sheet {
            None => Some(self.home),
            Some(name) => self
                .sheets
                .iter()
                .position(|s| s.eq_ignore_ascii_case(name)),
        };
        Some(match sheet {
            Some(sheet) if in_limits(first.0, first.1) && in_limits(last.0, last.1) => {
                Expr::Area(Area {
                    sheet,
                    rows: [first.1, last.1],
                    cols: [first.0, last.0],
                    fixed: [first.2, last.2],
                    single,
                })
            }
            _ => Expr::Bad,
        })
    }
}

// ---------------------------------------------------------------- workbook

#[derive(Clone, Debug)]
enum Content {
    Plain(Val),
    Formula(Rc<Expr>),
}

#[derive(Clone, Debug)]
pub(super) struct Book {
    names: Vec<String>,
    /// Filled cells of each sheet by row and column.
    sheets: Vec<BTreeMap<(i32, i32), Content>>,
}

impl Book {
    /// None when the file breaks a rule that makes it unreadable.
    pub(super) fn parse(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut names: Vec<String> = Vec::new();
        let mut raw = BTreeMap::new();
        for line in text.trim_start_matches('\u{feff}').lines() {
            if line.trim().is_empty() {
                continue;
            }
            let (place, content) = line.split_once('\t').unwrap_or((line, ""));
            let (name, cell) = place.trim().split_once('!')?;
            if name.len() > 31
                || !name.starts_with(|c: char| c.is_ascii_alphabetic())
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || cell.contains('$')
            {
                return None;
            }
            let (col, row, _) = address(cell)?;
            let content = content.trim();
            if !in_limits(col, row) || content.chars().count() > MAX_TEXT {
                return None;
            }
            let sheet = names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(name))
                .unwrap_or_else(|| {
                    names.push(name.into());
                    names.len() - 1
                });
            if raw.insert((sheet, row, col), content).is_some() {
                return None;
            }
        }
        if names.is_empty() || names.len() > MAX_SHEETS || raw.len() > MAX_CELLS {
            return None;
        }
        let mut sheets = vec![BTreeMap::new(); names.len()];
        for ((sheet, row, col), content) in raw {
            let content = match content.strip_prefix('=') {
                Some(f) => Content::Formula(Rc::new(Parser::formula(f, &names, sheet))),
                None if content.is_empty() => continue,
                None => Content::Plain(Val::content(content)),
            };
            sheets[sheet].insert((row, col), content);
        }
        Some(Self { names, sheets })
    }

    pub(super) fn sheet(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|n| n.eq_ignore_ascii_case(name))
    }

    pub(super) fn plain(&self, sheet: usize, row: i32, col: i32) -> Option<&Val> {
        match self.sheets[sheet].get(&(row, col)) {
            Some(Content::Plain(v)) => Some(v),
            _ => None,
        }
    }

    pub(super) fn set(&mut self, sheet: usize, row: i32, col: i32, value: Val) {
        self.sheets[sheet].insert((row, col), Content::Plain(value));
    }

    /// The sheet of this name, added empty if it is missing.
    pub(super) fn require(&mut self, name: &str) -> usize {
        self.sheet(name).unwrap_or_else(|| {
            self.names.push(name.into());
            self.sheets.push(BTreeMap::new());
            self.names.len() - 1
        })
    }

    /// Insert a row and fill it from the order row above, or below for the first one.
    pub(super) fn insert_row(&mut self, sheet: usize, row: i32) {
        for cells in &mut self.sheets {
            for content in cells.values_mut() {
                if let Content::Formula(e) = content {
                    Rc::make_mut(e).areas(&mut |a| {
                        if a.sheet == sheet {
                            for r in &mut a.rows {
                                *r += i32::from(*r >= row);
                            }
                        }
                    });
                }
            }
        }
        let cells = &mut self.sheets[sheet];
        let below = cells.split_off(&(row, 0));
        cells.extend(below.into_iter().map(|((r, c), v)| ((r + 1, c), v)));
        let source = if row > 2 { row - 1 } else { row + 1 };
        let copied: Vec<_> = cells
            .range((source, 0)..(source + 1, 0))
            .map(|((_, c), v)| {
                let mut v = v.clone();
                if let Content::Formula(e) = &mut v {
                    Rc::make_mut(e).areas(&mut |a| {
                        for (r, fixed) in a.rows.iter_mut().zip(a.fixed) {
                            *r += if fixed { 0 } else { row - source };
                        }
                    });
                }
                ((row, *c), v)
            })
            .collect();
        cells.extend(copied);
    }
}

/// All values of a workbook after one full recalculation.
pub(super) struct Calc {
    sheets: Vec<Values>,
    blank: Cell,
}
struct Values {
    height: i32,
    width: i32,
    cells: Vec<Cell>,
}
/// A formula waiting for the cells it reads.
struct Pending {
    place: (usize, i32, i32),
    formula: Rc<Expr>,
    reads: Vec<Rect>,
    area: usize,
    cell: usize,
    loops: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Ready,
    Waiting,
    Open,
    Loop,
}

impl Values {
    fn at(&self, row: i32, col: i32) -> Option<usize> {
        (row <= self.height && col <= self.width)
            .then(|| ((row - 1) * self.width + col - 1) as usize)
    }
}

impl Calc {
    /// None when the formulas read more cells than the format allows.
    pub(super) fn new(book: &Book) -> Option<Self> {
        let mut calc = Self {
            sheets: Vec::new(),
            blank: Ok(Val::Blank),
        };
        let mut marks = Vec::new();
        for cells in &book.sheets {
            let height = cells.keys().map(|k| k.0).max().unwrap_or(0);
            let width = cells.keys().map(|k| k.1).max().unwrap_or(0);
            let size = (height * width) as usize;
            let mut values = Values {
                height,
                width,
                cells: vec![Ok(Val::Blank); size],
            };
            let mut mark = vec![Mark::Ready; size];
            for (&(row, col), content) in cells {
                let i = values.at(row, col)?;
                match content {
                    Content::Plain(v) => values.cells[i] = Ok(v.clone()),
                    Content::Formula(_) => mark[i] = Mark::Waiting,
                }
            }
            calc.sheets.push(values);
            marks.push(mark);
        }
        let mut reads = 0;
        for (sheet, cells) in book.sheets.iter().enumerate() {
            for (&(row, col), content) in cells {
                if let Content::Formula(_) = content {
                    calc.settle(book, (sheet, row, col), &mut marks, &mut reads)?;
                }
            }
        }
        Some(calc)
    }

    /// Calculate one cell after everything it reads, with an explicit stack.
    fn settle(
        &mut self,
        book: &Book,
        start: (usize, i32, i32),
        marks: &mut [Vec<Mark>],
        reads: &mut usize,
    ) -> Option<()> {
        let mut stack: Vec<Pending> = Vec::new();
        let mut next = Some(start);
        loop {
            if let Some(place @ (sheet, row, col)) = next.take() {
                let i = self.sheets[sheet].at(row, col)?;
                if marks[sheet][i] == Mark::Waiting
                    && let Some(Content::Formula(e)) = book.sheets[sheet].get(&(row, col))
                {
                    marks[sheet][i] = Mark::Open;
                    let mut areas = Vec::new();
                    e.rects(&mut areas);
                    *reads += areas.iter().map(Rect::len).sum::<usize>();
                    if *reads > MAX_READS + SPARE_READS {
                        return None;
                    }
                    stack.push(Pending {
                        place,
                        formula: Rc::clone(e),
                        reads: areas,
                        area: 0,
                        cell: 0,
                        loops: false,
                    });
                }
            }
            let Some(top) = stack.last_mut() else {
                return Some(());
            };
            while let Some(rect) = top.reads.get(top.area) {
                if top.cell == rect.len() {
                    top.area += 1;
                    top.cell = 0;
                    continue;
                }
                let (row, col) = rect.nth(top.cell);
                let mark = self.sheets[rect.sheet]
                    .at(row, col)
                    .map(|i| marks[rect.sheet][i]);
                match mark {
                    Some(Mark::Waiting) => {
                        next = Some((rect.sheet, row, col));
                        break;
                    }
                    Some(Mark::Open | Mark::Loop) => top.loops = true,
                    _ => (),
                }
                top.cell += 1;
            }
            if next.is_none()
                && let Some(done) = stack.pop()
            {
                let (sheet, row, col) = done.place;
                let i = self.sheets[sheet].at(row, col)?;
                marks[sheet][i] = if done.loops { Mark::Loop } else { Mark::Ready };
                self.sheets[sheet].cells[i] = if done.loops {
                    Err(Bad)
                } else {
                    self.eval(&done.formula).map(|v| match v {
                        Val::Blank => Val::Num(Num::ZERO),
                        v => v,
                    })
                };
            }
        }
    }

    pub(super) fn at(&self, sheet: usize, (row, col): (i32, i32)) -> &Cell {
        let values = &self.sheets[sheet];
        values
            .at(row, col)
            .map_or(&self.blank, |i| &values.cells[i])
    }

    fn cells(&self, r: Rect) -> impl Iterator<Item = &Cell> {
        (0..r.len()).map(move |i| self.at(r.sheet, r.nth(i)))
    }

    fn eval(&self, e: &Expr) -> Cell {
        match e {
            Expr::Val(v) => Ok(v.clone()),
            Expr::Area(a) if a.single => {
                let r = a.rect()?;
                self.at(r.sheet, (r.row, r.col)).clone()
            }
            Expr::Bad | Expr::Area(_) => Err(Bad),
            Expr::Sign(odd, e) => {
                let n = self.eval(e)?.num()?;
                Ok(Val::Num(if *odd { n.neg() } else { n }))
            }
            Expr::Percent(e) => Ok(Val::Num(self.eval(e)?.num()?.div(Num::whole(100))?)),
            Expr::Chain(first, rest) => {
                let mut acc = self.eval(first)?;
                for (op, e) in rest {
                    acc = binary(op, &acc, &self.eval(e)?)?;
                }
                Ok(acc)
            }
            Expr::Call(name, args) => self.call(name, args),
        }
    }

    fn number(&self, e: &Expr) -> Result<Num, Bad> {
        self.eval(e)?.num()
    }
    fn whole(&self, e: &Expr) -> Result<i64, Bad> {
        self.number(e)?.int().ok_or(Bad)
    }

    fn call(&self, name: &str, args: &[Expr]) -> Cell {
        Ok(match name {
            "SUM" | "MIN" | "MAX" => self.fold(name, args)?,
            "SUMPRODUCT" => {
                let areas = args.iter().map(area).collect::<Result<Vec<_>, _>>()?;
                if areas.iter().any(|a| a.shape() != areas[0].shape()) {
                    return Err(Bad);
                }
                let mut sum = Num::ZERO;
                for i in 0..areas[0].len() {
                    let mut product = Num::whole(1);
                    for a in &areas {
                        product = product.mul(match self.at(a.sheet, a.nth(i)) {
                            Ok(Val::Num(n)) => *n,
                            Ok(_) => Num::ZERO,
                            Err(e) => return Err(*e),
                        })?;
                    }
                    sum = sum.add(product)?;
                }
                Val::Num(sum)
            }
            "SUMIF" => {
                let sum = area(args.get(2).unwrap_or(&args[0]))?;
                self.tally(Some(sum), &args[..2])?
            }
            "SUMIFS" => self.tally(Some(area(&args[0])?), &args[1..])?,
            "COUNTIF" | "COUNTIFS" => self.tally(None, args)?,
            "ROUND" | "ROUNDUP" | "ROUNDDOWN" => {
                Val::Num(self.number(&args[0])?.round(self.whole(&args[1])?, name)?)
            }
            "INT" => {
                let n = self.number(&args[0])?;
                Val::Num(Num::new(n.n.div_euclid(n.d), 1)?)
            }
            "ABS" => {
                let n = self.number(&args[0])?;
                Val::Num(if n.n < 0 { n.neg() } else { n })
            }
            "IF" => {
                if self.eval(&args[0])?.truth()? {
                    self.eval(&args[1])?
                } else {
                    args.get(2).map_or(Ok(Val::Bool(false)), |e| self.eval(e))?
                }
            }
            "IFERROR" => self.eval(&args[0]).or_else(|_| self.eval(&args[1]))?,
            "AND" | "OR" => {
                let mut seen = Vec::new();
                for arg in args {
                    if let Expr::Area(a) = arg {
                        for cell in self.cells(a.rect()?) {
                            let v = cell.as_ref().map_err(|e| *e)?;
                            if let Val::Num(_) | Val::Bool(_) = v {
                                seen.push(v.truth()?);
                            }
                        }
                    } else {
                        seen.push(self.eval(arg)?.truth()?);
                    }
                }
                if seen.is_empty() {
                    return Err(Bad);
                }
                Val::Bool(if name == "AND" {
                    !seen.contains(&false)
                } else {
                    seen.contains(&true)
                })
            }
            "NOT" => Val::Bool(!self.eval(&args[0])?.truth()?),
            "INDEX" => {
                let r = area(&args[0])?;
                let first = self.whole(&args[1])?;
                let (row, col) = match args.get(2) {
                    Some(e) => (first, self.whole(e)?),
                    None if r.width == 1 => (first, 1),
                    None if r.height == 1 => (1, first),
                    None => return Err(Bad),
                };
                if !(1..=i64::from(r.height)).contains(&row)
                    || !(1..=i64::from(r.width)).contains(&col)
                {
                    return Err(Bad);
                }
                self.at(r.sheet, (r.row + row as i32 - 1, r.col + col as i32 - 1))
                    .clone()?
            }
            "MATCH" => self.find(args)?,
            _ => return Err(Bad),
        })
    }

    fn fold(&self, name: &str, args: &[Expr]) -> Cell {
        let mut found: Option<Num> = None;
        let mut include = |n: Num| -> Result<(), Bad> {
            found = Some(match found {
                None => n,
                Some(old) if name == "SUM" => old.add(n)?,
                Some(old) if (n.cmp(old) == Ordering::Less) == (name == "MIN") => n,
                Some(old) => old,
            });
            Ok(())
        };
        for arg in args {
            if let Expr::Area(a) = arg {
                for cell in self.cells(a.rect()?) {
                    if let Val::Num(n) = cell.as_ref().map_err(|e| *e)? {
                        include(*n)?;
                    }
                }
            } else {
                include(self.number(arg)?)?;
            }
        }
        Ok(Val::Num(found.unwrap_or(Num::ZERO)))
    }

    fn find(&self, args: &[Expr]) -> Cell {
        let wanted = match self.eval(&args[0])? {
            Val::Blank => Val::Num(Num::ZERO),
            v => v,
        };
        let r = area(&args[1])?;
        let mode = args.get(2).map_or(Ok(1), |e| self.whole(e))?;
        if r.height > 1 && r.width > 1 {
            return Err(Bad);
        }
        let mut cells = self.cells(r);
        let position = match (mode, &wanted) {
            (0, _) => cells.position(|c| {
                c.as_ref()
                    .is_ok_and(|v| !matches!(v, Val::Blank) && v.same(&wanted))
            }),
            (1, Val::Num(x)) => cells
                .enumerate()
                .filter(|(_, c)| matches!(c, Ok(Val::Num(n)) if n.cmp(*x).is_le()))
                .last()
                .map(|(i, _)| i),
            _ => None,
        };
        Ok(Val::Num(Num::whole(position.ok_or(Bad)? as i64 + 1)))
    }

    /// Count the places where every criterion holds, or add `sum` there.
    fn tally(&self, sum: Option<Rect>, tests: &[Expr]) -> Cell {
        if !tests.len().is_multiple_of(2) {
            return Err(Bad);
        }
        let mut criteria = Vec::new();
        for pair in tests.chunks(2) {
            criteria.push((area(&pair[0])?, Criterion::new(&self.eval(&pair[1])?)));
        }
        let shape = criteria[0].0.shape();
        if criteria.iter().any(|(r, _)| r.shape() != shape)
            || sum.is_some_and(|r| r.shape() != shape)
        {
            return Err(Bad);
        }
        let mut total = Num::ZERO;
        for i in 0..criteria[0].0.len() {
            if !criteria
                .iter()
                .all(|(r, test)| test.holds(self.at(r.sheet, r.nth(i))))
            {
                continue;
            }
            match sum {
                None => total = total.add(Num::whole(1))?,
                Some(r) => {
                    if let Val::Num(n) = self.at(r.sheet, r.nth(i)).as_ref().map_err(|e| *e)? {
                        total = total.add(*n)?;
                    }
                }
            }
        }
        Ok(Val::Num(total))
    }
}

fn area(e: &Expr) -> Result<Rect, Bad> {
    match e {
        Expr::Area(a) => a.rect(),
        _ => Err(Bad),
    }
}

fn binary(op: &str, a: &Val, b: &Val) -> Cell {
    Ok(match op {
        "+" => Val::Num(a.num()?.add(b.num()?)?),
        "-" => Val::Num(a.num()?.add(b.num()?.neg())?),
        "*" => Val::Num(a.num()?.mul(b.num()?)?),
        "/" => Val::Num(a.num()?.div(b.num()?)?),
        "&" => {
            let text = a.show()? + &b.show()?;
            if text.chars().count() > MAX_TEXT {
                return Err(Bad);
            }
            Val::text(&text)
        }
        _ => Val::Bool(match (op, a.compare(b)) {
            ("=", order) => order == Some(Ordering::Equal),
            ("<>", order) => order != Some(Ordering::Equal),
            (_, None) => return Err(Bad),
            ("<", Some(order)) => order.is_lt(),
            ("<=", Some(order)) => order.is_le(),
            (">", Some(order)) => order.is_gt(),
            (_, Some(order)) => order.is_ge(),
        }),
    })
}

struct Criterion {
    op: &'static str,
    value: Val,
}
impl Criterion {
    fn new(v: &Val) -> Self {
        let Val::Text(s) = v else {
            let value = match v {
                Val::Blank => Val::Num(Num::ZERO),
                v => v.clone(),
            };
            return Self { op: "=", value };
        };
        let (op, rest) = OPERATORS[0]
            .iter()
            .find_map(|op| Some((*op, s.strip_prefix(op)?)))
            .unwrap_or(("=", s));
        let value = match Val::content(rest.trim()) {
            Val::Blank => Val::text(""),
            v => v,
        };
        Self { op, value }
    }
    fn holds(&self, cell: &Cell) -> bool {
        let Ok(v) = cell else { return false };
        let equal = match (v, &self.value) {
            (Val::Blank, Val::Text(t)) => t.is_empty(),
            (Val::Blank, _) => false,
            _ => v.same(&self.value),
        };
        match (self.op, v, &self.value) {
            ("=", ..) => equal,
            ("<>", ..) => !equal,
            (op, Val::Num(a), Val::Num(b)) => match op {
                "<" => a.cmp(*b).is_lt(),
                "<=" => a.cmp(*b).is_le(),
                ">" => a.cmp(*b).is_gt(),
                _ => a.cmp(*b).is_ge(),
            },
            _ => false,
        }
    }
}
