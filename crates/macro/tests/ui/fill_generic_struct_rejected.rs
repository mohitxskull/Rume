use rume_macros::Fill;

#[derive(Fill)]
#[fills(Post)]
struct Generic<T> {
    title: T,
}

fn main() {}
