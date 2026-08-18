//! Slash comments, block comments and string controls.

const NOTICE: &str = "// TODO: this lives in a string";

fn main() {
    let count = 1; // TODO(TASK-11): use the real count
    /* FIXME: the block below is a stub */
    println!("{count}");
}

/*
 * TODO(TASK-12): rewrite this module
 * The marker above is on an inner line of the block.
 */
