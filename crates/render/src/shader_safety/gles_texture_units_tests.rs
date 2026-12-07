//! Keep terrain stages within the texture units PowerVR GLES drivers handle.
//!
//! On OpenGL ES adapters, browsers translate WGSL to GLSL, which has no separate samplers.
//! Tint emits one combined sampler, and so one texture unit, for every (texture, sampler)
//! pair a stage samples with, and another for every texture read by a sampler-less builtin
//! such as `textureDimensions` or `textureLoad`. WebGPU validation counts textures, not
//! these units. Chromium limits PowerVR to 13 units for WebGL (`max_texture_image_units_13`),
//! and Dawn `bc34d95bda` does the same for WebGPU (`gl_limit_texture_image_units_to_13`),
//! rejecting larger pipelines. Builds without that toggle report 16 units on the POCO M7 Pro.

use std::collections::{BTreeSet, HashSet};

/// Texture units Dawn grants each ImgTec GLES shader stage.
const POWERVR_TEXTURE_UNITS: usize = 13;

/// A sampled texture's GLSL unit: its sampler, or `None` for a sampler-less read.
type Unit = (String, Option<String>);

#[test]
fn terrain_stages_fit_powervr_gles_texture_units() {
    let mut over = Vec::new();
    for (name, source) in [
        ("cube", include_str!("../chunk.wesl")),
        ("model", include_str!("../model.wesl")),
        ("liquid", include_str!("../liquid.wesl")),
        ("transparent", include_str!("../transparent_terrain.wesl")),
    ] {
        for definitions in [
            &[][..],
            &["PACKED_TERRAIN"][..],
            &["TERRAIN_UNITS"][..],
            &["ALPHA_TO_COVERAGE"][..],
            &["ENHANCED"][..],
            &["ENHANCED", "ALPHA_TO_COVERAGE"][..],
            &["PACKED_TERRAIN", "TERRAIN_UNITS"][..],
        ] {
            let source = crate::shader_source::composed(source, definitions);
            let module = naga::front::wgsl::parse_str(&source).unwrap();
            let mut sampled = false;
            for entry in &module.entry_points {
                let units = gles_texture_units(&module, &entry.function);
                sampled |= !units.is_empty();
                if units.len() > POWERVR_TEXTURE_UNITS {
                    over.push(format!(
                        "{name} {definitions:?} {}: {} units {units:?}",
                        entry.name,
                        units.len()
                    ));
                }
            }
            assert!(
                sampled,
                "{name} {definitions:?}: terrain textures must be counted"
            );
        }
    }
    assert!(
        over.is_empty(),
        "over {POWERVR_TEXTURE_UNITS} GLES texture units:\n{}",
        over.join("\n")
    );
}

/// The sampler-less query must count even when the same texture is also sampled.
#[test]
fn texture_queries_take_their_own_gles_unit() {
    let module = naga::front::wgsl::parse_str(
        "@group(0) @binding(0) var page: texture_2d_array<f32>;
        @group(0) @binding(1) var linear: sampler;
        @fragment fn fragment() -> @location(0) vec4<f32> {
            let size = vec2<f32>(textureDimensions(page, 0));
            return textureSample(page, linear, vec2(0.5) / size, 0);
        }",
    )
    .unwrap();
    let units = gles_texture_units(&module, &module.entry_points[0].function);
    assert_eq!(units.len(), 2, "{units:?}");
}

/// Globals that a call passes as each argument; `None` for values that name no global.
type Arguments = Vec<Option<naga::Handle<naga::GlobalVariable>>>;

/// Tint's combined samplers for one stage, following every call with the bindings it passes.
fn gles_texture_units(module: &naga::Module, entry: &naga::Function) -> BTreeSet<Unit> {
    let mut pending = vec![(entry, Arguments::new())];
    let mut visited = HashSet::new();
    let mut units = BTreeSet::new();
    while let Some((function, arguments)) = pending.pop() {
        let resolve =
            |expression: naga::Handle<naga::Expression>| match function.expressions[expression] {
                naga::Expression::GlobalVariable(handle) => Some(handle),
                naga::Expression::FunctionArgument(index) => {
                    arguments.get(index as usize).copied().flatten()
                }
                _ => None,
            };
        let global = |expression| {
            resolve(expression).unwrap_or_else(|| {
                panic!(
                    "texture or sampler from {:?}; resolve it before counting",
                    function.expressions[expression]
                )
            })
        };
        for (_, expression) in function.expressions.iter() {
            match *expression {
                naga::Expression::ImageSample { image, sampler, .. } => {
                    units.insert((
                        name(module, global(image)),
                        Some(name(module, global(sampler))),
                    ));
                }
                naga::Expression::ImageLoad { image, .. }
                | naga::Expression::ImageQuery { image, .. } => {
                    let image = global(image);
                    if !is_storage(module, image) {
                        units.insert((name(module, image), None));
                    }
                }
                _ => {}
            }
        }
        let mut sites = Vec::new();
        calls(&function.body, &mut sites);
        for (callee, call_arguments) in sites {
            let passed: Arguments = call_arguments
                .iter()
                .map(|&argument| resolve(argument))
                .collect();
            if visited.insert((callee, passed.clone())) {
                pending.push((&module.functions[callee], passed));
            }
        }
    }
    units
}

/// A called function and its argument expressions.
type CallSite<'a> = (
    naga::Handle<naga::Function>,
    &'a [naga::Handle<naga::Expression>],
);

/// Collects calls from every nested block, including branches a definition leaves in place.
fn calls<'a>(block: &'a naga::Block, sites: &mut Vec<CallSite<'a>>) {
    for statement in block.iter() {
        match statement {
            naga::Statement::Call {
                function,
                arguments,
                ..
            } => sites.push((*function, arguments.as_slice())),
            naga::Statement::Block(inner) => calls(inner, sites),
            naga::Statement::If { accept, reject, .. } => {
                calls(accept, sites);
                calls(reject, sites);
            }
            naga::Statement::Switch { cases, .. } => {
                for case in cases {
                    calls(&case.body, sites);
                }
            }
            naga::Statement::Loop {
                body, continuing, ..
            } => {
                calls(body, sites);
                calls(continuing, sites);
            }
            _ => {}
        }
    }
}

/// Storage textures bind image units, not texture units.
fn is_storage(module: &naga::Module, handle: naga::Handle<naga::GlobalVariable>) -> bool {
    matches!(
        module.types[module.global_variables[handle].ty].inner,
        naga::TypeInner::Image {
            class: naga::ImageClass::Storage { .. },
            ..
        }
    )
}

/// Names a binding in failure messages.
fn name(module: &naga::Module, handle: naga::Handle<naga::GlobalVariable>) -> String {
    module.global_variables[handle]
        .name
        .clone()
        .unwrap_or_else(|| format!("{handle:?}"))
}
