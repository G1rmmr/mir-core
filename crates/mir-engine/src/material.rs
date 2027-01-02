//! Bounded fragment programs for 2D sprites.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) const MAX_PROGRAMS_PER_SCENE: usize = 32;
pub(crate) const MAX_POST_EFFECTS: usize = 8;

/// Per-pixel color program for a sprite, tagged by its `version` field.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "version", rename_all = "snake_case", deny_unknown_fields)]
pub enum MaterialProgram {
    /// Line-based MIR material language: up to 24 named scalar operations over `r g b u v`, ending in `out R G B`; at most 2048 bytes.
    V1 {
        /// Program text in the MIR material language.
        source: String,
    },
    /// WGSL source defining `fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32>`; at most 8192 bytes.
    Wgsl {
        /// WGSL source text containing `user_material`.
        source: String,
    },
    /// WGSL v2 receives straight RGBA, original image UV, fixed-tick time in
    /// seconds, four user parameters and the extra color texture's sample.
    WgslV2 {
        /// Source defining `fn user_material_v2(rgba: vec4<f32>, uv: vec2<f32>,
        /// time: f32, parameters: vec4<f32>, extra: vec4<f32>) -> vec4<f32>`.
        source: String,
    },
}

impl MaterialProgram {
    /// Returns the authored source text of either version.
    pub fn source(&self) -> &str {
        match self {
            Self::V1 { source } | Self::Wgsl { source } | Self::WgslV2 { source } => source,
        }
    }

    /// RGB is linear and straight. UV is measured on the sampled original PNG,
    /// with the origin at its upper left. Legacy programs preserve engine-owned alpha.
    /// The v2 program may return RGBA.
    pub fn wgsl(&self) -> Result<String, String> {
        if let Self::Wgsl { source } = self {
            validate_wgsl_function(source, "user_material", &["vec3", "vec2"], "vec3", "")?;
            return Ok(source.clone());
        }
        if let Self::WgslV2 { source } = self {
            validate_wgsl_function(source, "user_material_v2", &["vec4", "vec2", "f32", "vec4", "vec4"], "vec4", "")?;
            return Ok(source.clone());
        }
        let source = self.source();
        if source.len() > 2048 {
            return Err("1:1: material source exceeds 2048 bytes".into());
        }
        let mut names = BTreeMap::from([
            ("r", "rgb.r".to_owned()),
            ("g", "rgb.g".to_owned()),
            ("b", "rgb.b".to_owned()),
            ("u", "uv.x".to_owned()),
            ("v", "uv.y".to_owned()),
        ]);
        let mut code =
            String::from("fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32> {\n");
        let mut has_output = false;
        for (index, line) in source.lines().enumerate() {
            let line = line.split('#').next().unwrap_or_default();
            let mut column = 0;
            let tokens: Vec<_> = line
                .split_ascii_whitespace()
                .map(|token| {
                    column += line[column..].find(token).unwrap_or_default();
                    let start = column;
                    column += token.len();
                    (token, start + 1)
                })
                .collect();
            let Some(&(name, start)) = tokens.first() else {
                continue;
            };
            let error = |col, reason: &str| format!("{}:{col}: {reason}", index + 1);
            if has_output {
                return Err(error(start, "out must be the last instruction"));
            }
            let operand = |(token, col): (&str, usize)| {
                if let Some(value) = names.get(token) {
                    Ok(value.clone())
                } else if let Ok(value) = token.parse::<f32>()
                    && (-8. ..=8.).contains(&value)
                {
                    Ok(format!("{value:?}"))
                } else {
                    Err(error(
                        col,
                        &format!("unknown input '{token}' or number outside [-8, 8]"),
                    ))
                }
            };
            if name == "out" {
                let [_, r, g, b] = tokens.as_slice() else {
                    return Err(error(start, "out requires three scalar inputs"));
                };
                let (r, g, b) = (operand(*r)?, operand(*g)?, operand(*b)?);
                code.push_str(&format!(
                    "return clamp(vec3<f32>({r}, {g}, {b}), vec3<f32>(0.), vec3<f32>(1.));\n"
                ));
                has_output = true;
                continue;
            }
            if names.len() >= 29 {
                return Err(error(
                    start,
                    "material programs allow at most 24 operations",
                ));
            }
            if name.len() > 24
                || !name.as_bytes()[0].is_ascii_alphabetic()
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || names.contains_key(name)
            {
                return Err(error(start, "expected a new ASCII name"));
            }
            let Some(&(op, op_col)) = tokens.get(1) else {
                return Err(error(start, "expected an operation after the name"));
            };
            let expected = match op {
                "abs" => 1,
                "add" | "sub" | "mul" | "min" | "max" | "step" => 2,
                "mix" => 3,
                _ => return Err(error(op_col, &format!("unknown operation '{op}'"))),
            };
            if tokens.len() != expected + 2 {
                return Err(error(
                    op_col,
                    &format!("{op} requires {expected} scalar inputs"),
                ));
            }
            let args = tokens[2..]
                .iter()
                .copied()
                .map(operand)
                .collect::<Result<Vec<_>, _>>()?;
            let expression = match op {
                "add" => format!("{} + {}", args[0], args[1]),
                "sub" => format!("{} - {}", args[0], args[1]),
                "mul" => format!("{} * {}", args[0], args[1]),
                _ => format!("{op}({})", args.join(", ")),
            };
            let slot = format!("value{}", names.len());
            code.push_str(&format!("let {slot} = clamp({expression}, -8.0, 8.0);\n"));
            names.insert(name, slot);
        }
        if !has_output {
            return Err(format!(
                "{}:1: expected out R G B",
                source.lines().count().max(1)
            ));
        }
        code.push_str("}\n");
        Ok(code)
    }
}

pub(crate) fn validate_wgsl_function(
    source: &str,
    entry: &str,
    parameters: &[&str],
    result: &str,
    prelude: &str,
) -> Result<(), String> {
    use naga::{ScalarKind, TypeInner, VectorSize};

    if source.len() > 8192 {
        return Err("WGSL exceeds 8192 bytes".into());
    }
    let source = format!("{prelude}{source}");
    let module = naga::front::wgsl::parse_str(&source).map_err(|error| error.emit_to_string(&source))?;
    if !module.global_variables.is_empty() || !module.entry_points.is_empty()
        || !module.constants.is_empty() || !module.overrides.is_empty()
        || module.types.iter().any(|(_, ty)| ty.name.is_some())
        || module.functions.len() != 1 + usize::from(!prelude.is_empty())
    {
        return Err("WGSL effects supply functions only. MIR owns shader bindings and entry points.".into());
    }
    let vector = |handle: naga::Handle<naga::Type>, expected| match module.types[handle].inner {
        TypeInner::Scalar(scalar) => expected == "f32" && scalar.kind == ScalarKind::Float && scalar.width == 4,
        TypeInner::Vector { size, scalar } if scalar.kind == ScalarKind::Float && scalar.width == 4 => {
            matches!((size, expected), (VectorSize::Bi, "vec2")
                | (VectorSize::Tri, "vec3") | (VectorSize::Quad, "vec4"))
        }
        _ => false,
    };
    let signature = module.functions.iter().any(|(_, function)| {
        function.name.as_deref() == Some(entry)
            && function.arguments.len() == parameters.len()
            && function.arguments.iter().zip(parameters).all(|(argument, expected)| vector(argument.ty, *expected))
            && function.result.as_ref().is_some_and(|value| vector(value.ty, result))
    });
    if !signature {
        return Err(format!("Expected {entry}({}) -> {result}<f32>", parameters.join(", ")));
    }
    naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty())
        .validate(&module)
        .map_err(|error| error.emit_to_string(&source))?;
    Ok(())
}

/// An asset is shared by UUID. Sprite fields override its surface, texture or program.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterialAsset {
    /// Display name of the material.
    pub name: String,
    /// Surface parameters used when the sprite sets no material of its own.
    pub surface: crate::authoring::Material2D,
    /// Texture asset used when the sprite sets no texture of its own; defaults to none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture: Option<Uuid>,
    /// Color program used when the sprite sets none; defaults to none. Cannot be combined with `graph`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<MaterialProgram>,
    /// Node graph compiled into the color program; defaults to none. Cannot be combined with `program`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph: Option<MaterialGraph>,
}

impl crate::Scene {
    /// Resolves each sprite's shared material reference into its own texture, surface and program fields, then clears the reference.
    ///
    /// Values the sprite already sets are kept. Fails when a referenced material is missing,
    /// sets both a program and a graph, or its graph does not compile.
    pub fn bake_materials(&mut self, assets: &BTreeMap<Uuid, MaterialAsset>) -> Result<(), String> {
        let mut programs = BTreeMap::new();
        for entity in &mut self.entities {
            let Some(visual) = &mut entity.visual else { continue };
            let Some(reference) = visual.material_asset.take() else { continue };
            let asset = assets.get(&reference).ok_or_else(|| format!("Missing material {reference}"))?;
            visual.texture = visual.texture.or(asset.texture);
            visual.material = visual.material.or(Some(asset.surface));
            if visual.material_program.is_none() {
                let program = match programs.entry(reference) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => entry.insert(asset.program()?),
                };
                visual.material_program.clone_from(program);
            }
        }
        Ok(())
    }
}

impl MaterialAsset {
    pub(crate) fn program(&self) -> Result<Option<MaterialProgram>, String> {
        match (&self.program, &self.graph) {
            (None, Some(graph)) => graph.compile().map(Some),
            (Some(_), Some(_)) => Err("Choose either a material program or a graph".into()),
            (program, None) => Ok(program.clone()),
        }
    }
}

/// Node graph that compiles to a [`MaterialProgram::V1`] program.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterialGraph {
    /// Nodes are stored in dependency order. Values can refer to earlier nodes.
    pub nodes: Vec<MaterialNode>,
    /// Inputs for the output red, green and blue channels, clamped to `[0, 1]`.
    pub output: [MaterialInput; 3],
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "input", rename_all = "snake_case", deny_unknown_fields)]
/// Scalar value read by a material graph node or output.
pub enum MaterialInput {
    /// Red channel of the sampled texel, linear and straight.
    Red,
    /// Green channel of the sampled texel, linear and straight.
    Green,
    /// Blue channel of the sampled texel, linear and straight.
    Blue,
    /// Horizontal texture coordinate, measured from the left of the source image.
    U,
    /// Vertical texture coordinate, measured from the top of the source image.
    V,
    /// Literal number; compilation rejects values outside `[-8, 8]`.
    Constant {
        /// The number itself, within `[-8, 8]`.
        value: f32,
    },
    /// Result of an earlier node by index; compilation rejects references to the same or later nodes.
    Node {
        /// Position of the referenced node in [`MaterialGraph::nodes`].
        index: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
/// Operation in a material graph. Each result is clamped to `[-8, 8]`.
pub enum MaterialNode {
    /// Sum `a + b`.
    Add {
        /// First addend.
        a: MaterialInput,
        /// Second addend.
        b: MaterialInput,
    },
    /// Product `a * b`.
    Multiply {
        /// First factor.
        a: MaterialInput,
        /// Second factor.
        b: MaterialInput,
    },
    /// WGSL `step(edge, value)`: 0 when `value` is below `edge`, otherwise 1.
    Step {
        /// Threshold the value is compared against.
        edge: MaterialInput,
        /// Value tested against `edge`.
        value: MaterialInput,
    },
    /// WGSL `mix(a, b, weight)`: linear blend from `a` to `b`.
    Mix {
        /// Result when `weight` is 0.
        a: MaterialInput,
        /// Result when `weight` is 1.
        b: MaterialInput,
        /// Blend factor between `a` and `b`.
        weight: MaterialInput,
    },
}

impl MaterialGraph {
    /// Compiles the graph into a validated [`MaterialProgram::V1`] program.
    ///
    /// Fails when the graph has more than 24 nodes or any input is invalid.
    pub fn compile(&self) -> Result<MaterialProgram, String> {
        use std::fmt::Write;
        if self.nodes.len() > 24 {
            return Err("A material graph can contain at most 24 nodes".into());
        }
        let input = |value, index| match value {
            MaterialInput::Red => Ok("r".to_owned()),
            MaterialInput::Green => Ok("g".to_owned()),
            MaterialInput::Blue => Ok("b".to_owned()),
            MaterialInput::U => Ok("u".to_owned()),
            MaterialInput::V => Ok("v".to_owned()),
            MaterialInput::Constant { value } if (-8.0..=8.).contains(&value) => Ok(format!("{value:?}")),
            MaterialInput::Node { index: prior } if usize::from(prior) < index => Ok(format!("node{prior}")),
            _ => Err(format!("Invalid input at material graph node {index}")),
        };
        let mut source = String::new();
        for (index, operation) in self.nodes.iter().copied().enumerate() {
            let (name, arguments) = match operation {
                MaterialNode::Add { a, b } => ("add", [Some(a), Some(b), None]),
                MaterialNode::Multiply { a, b } => ("mul", [Some(a), Some(b), None]),
                MaterialNode::Step { edge, value } => ("step", [Some(edge), Some(value), None]),
                MaterialNode::Mix { a, b, weight } => ("mix", [Some(a), Some(b), Some(weight)]),
            };
            write!(source, "node{index} {name}").unwrap();
            for argument in arguments.into_iter().flatten() {
                write!(source, " {}", input(argument, index)?).unwrap();
            }
            source.push('\n');
        }
        source.push_str("out");
        for argument in self.output {
            write!(source, " {}", input(argument, self.nodes.len())?).unwrap();
        }
        let program = MaterialProgram::V1 { source };
        program.wgsl()?;
        Ok(program)
    }
}

/// Ordered fullscreen passes. Each reads the previous pass at the current UV.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case", deny_unknown_fields)]
pub enum PostEffect {
    /// Replaces color with its Rec. 709 luminance.
    Grayscale,
    /// Inverts RGB, keeping alpha.
    Invert,
    /// Darkens toward the screen edges, by up to 55%.
    Vignette,
    /// WGSL source defining `fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32>`, which may call `sample_previous(uv)`; at most 8192 bytes.
    Wgsl {
        /// WGSL source text containing `post_effect`.
        source: String,
    },
}

impl PostEffect {
    /// Stock passes available for explicit selection in authoring tools.
    ///
    /// These passes require no imported files. A scene's `post_process` list
    /// contains only the passes selected for that scene.
    pub const BUILT_INS: [Self; 3] = [Self::Grayscale, Self::Invert, Self::Vignette];

    #[cfg(feature = "post-fx")]
    pub(crate) fn wgsl(&self) -> &str {
        match self {
            Self::Grayscale =>
                "fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
                    return vec4<f32>(vec3<f32>(dot(rgba.rgb, vec3<f32>(0.2126, 0.7152, 0.0722))), rgba.a);
                }",
            Self::Invert =>
                "fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
                    return vec4<f32>(1.0 - rgba.rgb, rgba.a);
                }",
            Self::Vignette =>
                "fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
                    return vec4<f32>(rgba.rgb * (1.0 - 0.55 * smoothstep(0.2, 0.7, length(uv - 0.5))), rgba.a);
                }",
            Self::Wgsl { source } => source,
        }
    }
}

pub(crate) fn validate_post_effects(effects: &[PostEffect]) -> Result<(), String> {
    if effects.len() > MAX_POST_EFFECTS {
        return Err("A scene can run at most eight authored post-processing passes".into());
    }
    for effect in effects {
        if let PostEffect::Wgsl { source } = effect {
            validate_wgsl_function(
                source, "post_effect", &["vec4", "vec2"], "vec4",
                "fn sample_previous(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }\n",
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn material_graph_checks_dependencies_and_wgsl_signature() {
        let mut graph = MaterialGraph {
            nodes: vec![MaterialNode::Multiply {
                a: MaterialInput::Red,
                b: MaterialInput::Constant { value: 0.5 },
            }],
            output: [MaterialInput::Node { index: 0 }, MaterialInput::Green, MaterialInput::Blue],
        };
        assert!(graph.compile().unwrap().wgsl().unwrap().contains("rgb.r * 0.5"));
        graph.nodes[0] = MaterialNode::Multiply {
            a: MaterialInput::Node { index: 0 },
            b: MaterialInput::Red,
        };
        assert!(graph.compile().unwrap_err().contains("Invalid input"));
        let program = MaterialProgram::Wgsl {
            source: "fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec4<f32> {
                return vec4<f32>(rgb, 1.0);
            }".into(),
        };
        assert!(program.wgsl().unwrap_err().contains("Expected user_material"));
        let conflict = PostEffect::Wgsl { source: "struct Vertex { value: vec4<f32> }
            fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
                return Vertex(rgba).value;
            }".into() };
        assert!(validate_post_effects(&[conflict]).is_err());
    }

    #[test]
    fn rejects_bad_binding_at_source_and_seals_generated_identifiers() {
        let material = |source: &str| MaterialProgram::V1 {
            source: source.into(),
        };
        assert_eq!(
            material("# redirection\nmask step 0.5  missing\nout mask g b")
                .wgsl()
                .unwrap_err(),
            "2:16: unknown input 'missing' or number outside [-8, 8]"
        );
        assert!(
            material("let mul r 0.1\nout let g b")
                .wgsl()
                .unwrap()
                .contains("value5")
        );
        assert!(material("g mul r 1\nout g g b").wgsl().is_err());
        assert!(material("out r g NaN").wgsl().is_err());
        assert!(material("value abs 9\nout value v 0").wgsl().is_err());
        assert!(material("out r g b\nnew add r b").wgsl().is_err());
        assert!(material("out r g").wgsl().is_err());
    }
}
