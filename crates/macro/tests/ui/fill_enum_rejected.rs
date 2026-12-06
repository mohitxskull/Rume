use rume_macros::Fill;

#[derive(Fill)]
#[fills(Post)]
enum BadEnum {
    A,
    B,
}

fn main() {}
