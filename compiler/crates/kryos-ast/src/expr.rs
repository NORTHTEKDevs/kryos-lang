use crate::stmt::{Block, Stmt};
use crate::types::TypeExpr;
use kryos_errors::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Eq,
    Neq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Pipe,
    MatMul,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    BitNot,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub name: String,
    pub ty: Option<TypeExpr>,
    pub default: Option<Box<Expr>>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Box<Expr>>,
    pub body: Box<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Pattern {
    Wildcard {
        span: Span,
    },
    Ident {
        name: String,
        mutable: bool,
        span: Span,
    },
    Literal {
        expr: Box<Expr>,
        span: Span,
    },
    Tuple {
        elements: Vec<Pattern>,
        span: Span,
    },
    Struct {
        name: String,
        fields: Vec<(String, Pattern)>,
        span: Span,
    },
    Enum {
        name: String,
        variant: String,
        fields: Vec<Pattern>,
        span: Span,
    },
    Or {
        patterns: Vec<Pattern>,
        span: Span,
    },
}

impl Pattern {
    /// The source span covering this pattern.
    pub fn span(&self) -> Span {
        match self {
            Pattern::Wildcard { span }
            | Pattern::Ident { span, .. }
            | Pattern::Literal { span, .. }
            | Pattern::Tuple { span, .. }
            | Pattern::Struct { span, .. }
            | Pattern::Enum { span, .. }
            | Pattern::Or { span, .. } => *span,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StringPart {
    Literal(String),
    Expr(Box<Expr>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    IntLiteral {
        value: i64,
        span: Span,
    },
    FloatLiteral {
        value: f64,
        span: Span,
    },
    StringLiteral {
        value: String,
        span: Span,
    },
    InterpolatedString {
        parts: Vec<StringPart>,
        span: Span,
    },
    CharLiteral {
        value: char,
        span: Span,
    },
    BoolLiteral {
        value: bool,
        span: Span,
    },
    NoneLiteral {
        span: Span,
    },

    Identifier {
        name: String,
        span: Span,
    },
    FieldAccess {
        object: Box<Expr>,
        field: String,
        span: Span,
    },
    IndexAccess {
        object: Box<Expr>,
        index: Box<Expr>,
        span: Span,
    },

    BinaryOp {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
        span: Span,
    },
    UnaryOp {
        op: UnOp,
        operand: Box<Expr>,
        span: Span,
    },

    FnCall {
        callee: Box<Expr>,
        args: Vec<Expr>,
        span: Span,
    },
    MethodCall {
        object: Box<Expr>,
        method: String,
        args: Vec<Expr>,
        span: Span,
    },
    StaticMethodCall {
        type_name: String,
        method: String,
        args: Vec<Expr>,
        span: Span,
    },

    ArrayLiteral {
        elements: Vec<Expr>,
        span: Span,
    },
    TupleLiteral {
        elements: Vec<Expr>,
        span: Span,
    },
    MapLiteral {
        entries: Vec<(Expr, Expr)>,
        span: Span,
    },
    StructLiteral {
        name: String,
        fields: Vec<(String, Expr)>,
        span: Span,
    },

    Lambda {
        params: Vec<Param>,
        ret_ty: Option<TypeExpr>,
        body: Box<Expr>,
        span: Span,
    },

    IfExpr {
        condition: Box<Expr>,
        then_branch: Block,
        else_branch: Option<Block>,
        span: Span,
    },
    MatchExpr {
        subject: Box<Expr>,
        arms: Vec<MatchArm>,
        span: Span,
    },
    RangeExpr {
        start: Option<Box<Expr>>,
        end: Option<Box<Expr>>,
        inclusive: bool,
        span: Span,
    },

    PipeExpr {
        left: Box<Expr>,
        right: Box<Expr>,
        span: Span,
    },

    /// Borrow expression: `&x` (immutable) or `&mut x` (mutable).
    Borrow {
        inner: Box<Expr>,
        mutable: bool,
        span: Span,
    },
    /// Dereference expression: `*x`.
    Deref {
        inner: Box<Expr>,
        span: Span,
    },

    SharedExpr {
        inner: Box<Expr>,
        span: Span,
    },
    MoveExpr {
        inner: Box<Expr>,
        span: Span,
    },
    WeakExpr {
        inner: Box<Expr>,
        span: Span,
    },

    ComptimeBlock {
        body: Block,
        span: Span,
    },
    QuantumBlock {
        body: Block,
        span: Span,
    },
    /// `unsafe { ... }` - semantically a plain block, but the marker is
    /// tracked by the type-checker so raw-pointer operations (`*ptr`) outside
    /// any unsafe block are rejected with E0500.
    UnsafeBlock {
        body: Block,
        span: Span,
    },

    Cast {
        expr: Box<Expr>,
        ty: TypeExpr,
        span: Span,
    },
    Block {
        block: Block,
        span: Span,
    },

    /// Await expression: `await expr`
    Await {
        value: Box<Expr>,
        span: Span,
    },
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Self::IntLiteral { span, .. }
            | Self::FloatLiteral { span, .. }
            | Self::StringLiteral { span, .. }
            | Self::InterpolatedString { span, .. }
            | Self::CharLiteral { span, .. }
            | Self::BoolLiteral { span, .. }
            | Self::NoneLiteral { span }
            | Self::Identifier { span, .. }
            | Self::FieldAccess { span, .. }
            | Self::IndexAccess { span, .. }
            | Self::BinaryOp { span, .. }
            | Self::UnaryOp { span, .. }
            | Self::FnCall { span, .. }
            | Self::MethodCall { span, .. }
            | Self::StaticMethodCall { span, .. }
            | Self::ArrayLiteral { span, .. }
            | Self::TupleLiteral { span, .. }
            | Self::MapLiteral { span, .. }
            | Self::StructLiteral { span, .. }
            | Self::Lambda { span, .. }
            | Self::IfExpr { span, .. }
            | Self::MatchExpr { span, .. }
            | Self::RangeExpr { span, .. }
            | Self::PipeExpr { span, .. }
            | Self::Borrow { span, .. }
            | Self::Deref { span, .. }
            | Self::SharedExpr { span, .. }
            | Self::MoveExpr { span, .. }
            | Self::WeakExpr { span, .. }
            | Self::ComptimeBlock { span, .. }
            | Self::QuantumBlock { span, .. }
            | Self::UnsafeBlock { span, .. }
            | Self::Cast { span, .. }
            | Self::Block { span, .. }
            | Self::Await { span, .. } => *span,
        }
    }
}

/// An integer element that has no type of its own: an integer literal, a negated one, arithmetic
/// made only of those, or an `if` (with `else`) / `match` / block whose every result is one of
/// those, at any depth. In an array literal such an element takes the type of the typed integer
/// elements beside it. The checker and the MIR both decide this here, so they cannot disagree.
pub fn is_int_literal_like(e: &Expr) -> bool {
    match e {
        Expr::IntLiteral { .. } => true,
        Expr::UnaryOp { op: UnOp::Neg, operand, .. } => is_int_literal_like(operand),
        Expr::BinaryOp { op, left, right, .. } => {
            matches!(
                op,
                BinOp::Add
                    | BinOp::Sub
                    | BinOp::Mul
                    | BinOp::Div
                    | BinOp::Mod
                    | BinOp::BitAnd
                    | BinOp::BitOr
                    | BinOp::BitXor
                    | BinOp::Shl
                    | BinOp::Shr
            ) && is_int_literal_like(left)
                && is_int_literal_like(right)
        }
        Expr::IfExpr { then_branch, else_branch: Some(else_branch), .. } => {
            block_is_int_literal_like(then_branch) && block_is_int_literal_like(else_branch)
        }
        Expr::MatchExpr { arms, .. } => !arms.is_empty() && arms.iter().all(|a| is_int_literal_like(&a.body)),
        Expr::Block { block, .. } => block_is_int_literal_like(block),
        _ => false,
    }
}

/// G4 round 36: the immutable module-level `let`s whose value is a scalar constant expression
/// (literals, unary / binary operators, casts, `char_from` of those, and other such constants)
/// and may therefore be inlined at every use. Every other module-level `let` is evaluated once
/// and stored like a `let mut` (inlining re-ran its initializer at every use: a fresh
/// `atomic_int(0)` per use, a write into a global array lost, a user function's side effects
/// repeated). The checker and the MIR both decide this here, so they cannot disagree.
pub fn inline_global_names<'a>(globals: &[(&'a str, &'a Expr)]) -> std::collections::HashSet<String> {
    fn ok(e: &Expr, set: &std::collections::HashSet<String>) -> bool {
        match e {
            Expr::IntLiteral { .. }
            | Expr::FloatLiteral { .. }
            | Expr::StringLiteral { .. }
            | Expr::CharLiteral { .. }
            | Expr::BoolLiteral { .. } => true,
            Expr::UnaryOp { operand, .. } => ok(operand, set),
            Expr::BinaryOp { left, right, .. } => ok(left, set) && ok(right, set),
            Expr::Cast { expr, .. } => ok(expr, set),
            Expr::Identifier { name, .. } => set.contains(name),
            Expr::FnCall { callee, args, .. } => {
                matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "char_from")
                    && args.iter().all(|a| ok(a, set))
            }
            _ => false,
        }
    }
    let mut set: std::collections::HashSet<String> = globals.iter().map(|(n, _)| n.to_string()).collect();
    loop {
        let before = set.len();
        let keep: std::collections::HashSet<String> =
            globals.iter().filter(|(n, e)| set.contains(*n) && ok(e, &set)).map(|(n, _)| n.to_string()).collect();
        set = keep;
        if set.len() == before {
            return set;
        }
    }
}

/// A block whose value (its last statement) is literal-only; an `if` statement with `else`
/// counts when every branch is.
pub fn block_is_int_literal_like(b: &Block) -> bool {
    match b.stmts.last() {
        Some(Stmt::Expr { expr, .. }) => is_int_literal_like(expr),
        Some(Stmt::If { then_block, elif_clauses, else_block: Some(else_block), .. }) => {
            block_is_int_literal_like(then_block)
                && elif_clauses.iter().all(|(_, b)| block_is_int_literal_like(b))
                && block_is_int_literal_like(else_block)
        }
        _ => false,
    }
}

/// One value of a join: an array element, an `if` branch or a `match` arm.
#[derive(Clone, Copy)]
pub enum JoinPart<'a> {
    Expr(&'a Expr),
    Block(&'a Block),
}

impl JoinPart<'_> {
    pub fn is_int_literal_like(&self) -> bool {
        match self {
            JoinPart::Expr(e) => is_int_literal_like(e),
            JoinPart::Block(b) => block_is_int_literal_like(b),
        }
    }

    pub fn span(&self) -> Span {
        match self {
            JoinPart::Expr(e) => e.span(),
            JoinPart::Block(b) => b.span,
        }
    }
}

/// The parts of a join that share one integer type (follow-up 17): the elements of an array
/// literal, both branches of an `if` with `else`, every arm of a `match`. Empty for anything else.
pub fn join_parts(e: &Expr) -> Vec<JoinPart<'_>> {
    match e {
        Expr::ArrayLiteral { elements, .. } => elements.iter().map(JoinPart::Expr).collect(),
        Expr::IfExpr { then_branch, else_branch: Some(else_branch), .. } => {
            vec![JoinPart::Block(then_branch), JoinPart::Block(else_branch)]
        }
        Expr::MatchExpr { arms, .. } => arms.iter().map(|a| JoinPart::Expr(&a.body)).collect(),
        _ => Vec::new(),
    }
}

/// The part that decides a join's integer type: the first that is not literal-only (the
/// literal-only parts take its type, in any order). `None` when every part is literal-only, and
/// then the widest literal decides. The checker and the MIR both ask this, so they agree.
pub fn typed_join_part(parts: &[JoinPart<'_>]) -> Option<usize> {
    parts.iter().position(|p| !p.is_int_literal_like())
}
