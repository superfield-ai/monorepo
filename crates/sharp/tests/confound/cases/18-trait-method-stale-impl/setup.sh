#!/usr/bin/env bash
# B7: a adds a required method to a trait and implements it for every
# existing type. b adds a new implementor of the old trait shape. Git merges
# clean; the new impl lacks the method. No body can be invented: dilemma.
source "$(dirname "${BASH_SOURCE[0]}")/../_lib.sh"
repo_init "$1"
crate confound_trait_method

cat > src/lib.rs <<'EOF'
pub mod shapes;

pub trait Shape {
    fn area(&self) -> f64;
}

pub struct Square(pub f64);

impl Shape for Square {
    fn area(&self) -> f64 {
        self.0 * self.0
    }
}
EOF
cat > src/shapes.rs <<'EOF'
use crate::Shape;

pub struct Circle(pub f64);

impl Shape for Circle {
    fn area(&self) -> f64 {
        3.14159 * self.0 * self.0
    }
}
EOF
commit base

branch a
cat > src/lib.rs <<'EOF'
pub mod shapes;

pub trait Shape {
    fn area(&self) -> f64;
    fn name(&self) -> &'static str;
}

pub struct Square(pub f64);

impl Shape for Square {
    fn area(&self) -> f64 {
        self.0 * self.0
    }
    fn name(&self) -> &'static str {
        "square"
    }
}
EOF
cat > src/shapes.rs <<'EOF'
use crate::Shape;

pub struct Circle(pub f64);

impl Shape for Circle {
    fn area(&self) -> f64 {
        3.14159 * self.0 * self.0
    }
    fn name(&self) -> &'static str {
        "circle"
    }
}
EOF
commit "a: shapes have names"

branch b
cat >> src/shapes.rs <<'EOF'

pub struct Rect(pub f64, pub f64);

impl Shape for Rect {
    fn area(&self) -> f64 {
        self.0 * self.1
    }
}
EOF
commit "b: add Rect"
