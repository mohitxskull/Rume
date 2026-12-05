use rume_macros::Fill;

#[derive(Fill)]
#[fills(Post)]
union BadUnion {
    a: u32,
    b: u32,
}

fn main() {}
