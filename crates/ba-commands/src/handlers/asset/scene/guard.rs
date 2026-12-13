//! One RAII transaction over the scene state both native exporters borrow.
//!
//! [`SceneRestoreGuard`] captures the frame and subframe, the interaction mode, the active object,
//! the selection and the animation data blocks whose action or NLA state is swapped.
//! [`MeshScope`] owns the temporary evaluated mesh and the modifier toggles of one mesh read.
//! Both restore through an explicit fallible `finish`, and both restore in `Drop` as well, so an
//! unwind cannot leave a disabled modifier or a temporary mesh behind either.

use super::animation;
use super::rna::R;
use super::{Handles, Result};
use blender_sys::BlenderEngine;

/// A temporary mesh an exporter must clear before restoring modifiers.
struct TempMesh {
    owner: R,
}

/// The temporary geometry and modifier state of one evaluated-mesh read.
pub struct MeshScope {
    modifiers: Vec<R>,
    mesh: Option<TempMesh>,
    finished: bool,
}

impl MeshScope {
    pub fn new() -> Self {
        Self {
            modifiers: Vec::new(),
            mesh: None,
            finished: false,
        }
    }

    /// Switch a modifier's viewport evaluation off, remembering to switch it back on.
    pub fn disable_modifier(&mut self, modifier: R) -> Result<()> {
        if modifier.boolean("show_viewport")? {
            modifier.set_bool("show_viewport", false)?;
            self.modifiers.push(modifier);
        }
        Ok(())
    }

    /// Remember the owner of a temporary mesh (`to_mesh`) so it is cleared before restoring.
    pub fn temporary_mesh(&mut self, owner: R) {
        self.mesh = Some(TempMesh { owner });
    }

    /// Clear the temporary mesh and re-enable the modifiers, reporting the first failure after
    /// attempting every restoration.
    pub fn finish(mut self) -> Result<()> {
        self.finished = true;
        self.restore()
    }

    fn restore(&mut self) -> Result<()> {
        let mut result: Result<()> = Ok(());
        let mut keep = |error: Result<()>| {
            if result.is_ok() {
                result = error;
            }
        };
        if let Some(mesh) = self.mesh.take() {
            keep(mesh.owner.invoke("to_mesh_clear").map(|_| ()));
        }
        for modifier in self.modifiers.drain(..).rev() {
            keep(modifier.set_bool("show_viewport", true));
        }
        result
    }
}

impl Default for MeshScope {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MeshScope {
    fn drop(&mut self) {
        if !self.finished && (self.mesh.is_some() || !self.modifiers.is_empty()) {
            let _ = self.restore();
        }
    }
}

/// State an exporter borrows from the user's scene, restored as one transaction.
pub struct SceneRestoreGuard {
    scene: R,
    frame: i32,
    subframe: f32,
    mode: String,
    active: Option<R>,
    selection: Vec<R>,
    animation: Vec<animation::Saved>,
    /// Keeps the RNA handle table alive for as long as the guard owns state in it.
    _handles: Option<Handles>,
    /// The engine the guard was created from; it outlives the guard by contract.
    engine: *const BlenderEngine,
    finished: bool,
}

impl SceneRestoreGuard {
    /// Capture the scene state a caller is about to change. `initial_frame` moves to that frame
    /// when given.
    pub fn capture(engine: &BlenderEngine, initial_frame: Option<i32>) -> Result<Self> {
        let handles = Handles::acquire()?;
        let context = R::context()?;
        let scene = context.ptr("scene")?;
        let layer = context.ptr("view_layer")?.ptr("objects")?;
        let active = layer.opt("active")?;
        let selection = layer
            .items()?
            .into_iter()
            .filter(|ob| ob.call_bool("select_get").unwrap_or(false))
            .collect::<Vec<_>>();
        let guard = Self {
            scene,
            frame: scene.int("frame_current")?,
            subframe: scene.num("frame_subframe")?,
            mode: context.string("mode").unwrap_or_else(|_| "OBJECT".into()),
            active,
            selection,
            animation: vec![],
            _handles: Some(handles),
            engine,
            finished: false,
        };
        if let Some(frame) = initial_frame {
            guard
                .scene
                .frame_set(frame, 0.)
                .map_err(|error| error.to_string())?;
        }
        Ok(guard)
    }

    pub fn scene(&self) -> R {
        self.scene
    }

    /// Adopt animation state captured by [`animation::Saved`]; it is restored by `finish`.
    pub fn adopt_animation(&mut self, saved: Vec<animation::Saved>) {
        self.animation.extend(saved);
    }

    /// Restore everything this guard changed. Every step is attempted; the first failure is
    /// returned, so a caller can report it instead of losing it.
    pub fn finish(mut self, engine: &BlenderEngine) -> Result<()> {
        self.finished = true;
        self.restore(engine)
    }

    fn restore(&mut self, engine: &BlenderEngine) -> Result<()> {
        let mut result: Result<()> = Ok(());
        let mut keep = |error: Result<()>| {
            if result.is_ok() {
                result = error;
            }
        };
        keep(animation::Restore::new(std::mem::take(&mut self.animation)).finish());
        keep(
            self.scene
                .frame_set(self.frame, self.subframe)
                .map_err(|error| error.to_string()),
        );
        if let Ok(context) = R::context() {
            if self
                .mode
                .ne(&context.string("mode").unwrap_or_else(|_| "OBJECT".into()))
            {
                keep(
                    engine
                        .op_call_json(
                            "OBJECT_OT_mode_set",
                            &format!("{{\"mode\":\"{}\"}}", self.mode),
                            None,
                        )
                        .map(|_| ())
                        .map_err(|error| error.message),
                );
            }
            if let Ok(layer) = context.ptr("view_layer").and_then(|l| l.ptr("objects")) {
                keep(layer.set_ptr("active", self.active));
                for ob in &self.selection {
                    keep(
                        ob.exec("select_set", &[super::rna::Arg::Bool(true)])
                            .map(|_| ()),
                    );
                }
            }
        }
        keep(engine.depsgraph_update().map_err(|error| error.message));
        result
    }
}

impl Drop for SceneRestoreGuard {
    fn drop(&mut self) {
        if self.finished || self.animation.is_empty() && self.selection.is_empty() {
            return;
        }
        // An unwind path: the engine outlives the guard, which every caller creates inside the
        // export call that owns the borrow.
        // SAFETY: `SceneRestoreGuard::capture` stores the engine reference for the guard's
        // lifetime, and the guard never outlives the export that created it.
        let engine = unsafe { &*self.engine };
        let _ = self.restore(engine);
    }
}
