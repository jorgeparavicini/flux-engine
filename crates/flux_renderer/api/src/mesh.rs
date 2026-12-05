use std::fmt::Debug;

pub use flux_shader_types::Vertex;

/// Geometry as the application authors it: vertices plus optional indices.
///
/// Vertices are [`Vertex`], the type the forward shaders read, so a mesh
/// uploads as it is: no per-type layout to describe or convert.
pub struct Mesh {
    pub vertices: Vec<Vertex>,
    pub indices: Option<Vec<u32>>,
}

impl Debug for Mesh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mesh")
            .field("vertices", &self.vertices.len())
            .field(
                "indices",
                &self.indices.as_ref().map_or(0, std::vec::Vec::len),
            )
            .finish()
    }
}
