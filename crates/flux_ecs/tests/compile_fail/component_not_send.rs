use flux_ecs::Component;

#[derive(Component)]
struct Shared(std::rc::Rc<u8>);

fn main() {}
