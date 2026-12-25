pub trait Base {
    fn run(&self) -> i32 {
        1
    }
}

/// Answer one when asked.
pub fn helper(x: bool) -> i32 {
    if x {
        1
    } else {
        0
    }
}
