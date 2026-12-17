//! Physics v2 constraints between authored bodies in a single scene.
use crate::{BodyKind, Entity, PhysicsVersion, Project};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Which relative motions a joint allows.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JointKind {
    /// The anchors coincide while the bodies rotate freely around them.
    Revolute,
    /// The bodies slide along a local axis without relative rotation.
    Prismatic,
    /// Neither translation nor rotation is allowed between the joint frames.
    Fixed,
    /// Keep the anchors a specified distance apart.
    Distance,
}

/// One joint owned by a dynamic body. Anchors are local offsets in world units.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Joint2D {
    /// Constraint type.
    pub kind: JointKind,
    /// UUID of the other body in this scene.
    pub target: Uuid,
    /// Anchor on the owner, relative to its origin.
    #[serde(default, skip_serializing_if = "is_origin")]
    pub anchor: [f32; 2],
    /// Anchor on the target, relative to its origin.
    #[serde(default, skip_serializing_if = "is_origin")]
    pub target_anchor: [f32; 2],
    /// Prismatic direction in the owner's local frame. Defaults to positive X.
    #[serde(default = "default_axis", skip_serializing_if = "is_default_axis")]
    pub axis: [f32; 2],
    /// Separation for a distance joint in world units. Defaults to one.
    #[serde(
        default = "default_distance",
        skip_serializing_if = "is_default_distance"
    )]
    pub distance: f32,
    /// Whether the two linked bodies can collide with one another.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub contacts_enabled: bool,
}

fn is_origin(value: &[f32; 2]) -> bool {
    *value == [0.; 2]
}

fn default_axis() -> [f32; 2] {
    [1., 0.]
}

fn is_default_axis(value: &[f32; 2]) -> bool {
    *value == default_axis()
}

fn default_distance() -> f32 {
    1.
}

fn is_default_distance(value: &f32) -> bool {
    *value == default_distance()
}

fn endpoints(owner: &Entity, target: &Entity) -> Result<(), &'static str> {
    if owner.id == target.id {
        return Err("cannot target its own body");
    }
    if owner.player_controller.is_some() || target.player_controller.is_some() {
        return Err("cannot connect a player controller");
    }
    if owner
        .body
        .as_ref()
        .is_none_or(|b| b.kind != BodyKind::Dynamic)
    {
        return Err("requires a dynamic owner");
    }
    if target.body.is_none() {
        return Err("requires a target with a body");
    }
    if owner.gameplay.spawn_capacity > 0 || target.gameplay.spawn_capacity > 0 {
        return Err("cannot connect a spawn prototype");
    }
    if target.joint.is_some_and(|other| other.target == owner.id) {
        return Err("duplicates the reverse connection between these bodies");
    }
    Ok(())
}

// Parents carry their children with them. Reject malformed ancestry here too,
// since validation can visit a joint before it checks its target's hierarchy.
fn persistent(nodes: &BTreeMap<Uuid, &Entity>, mut id: Uuid) -> bool {
    for _ in 0..nodes.len() {
        let Some(e) = nodes.get(&id) else { return true };
        if e.gameplay.persist {
            return true;
        }
        let Some(parent) = e.parent else { return false };
        id = parent;
    }
    true
}

impl Joint2D {
    /// Creates a joint between the local origins, with contacts disabled.
    pub fn new(kind: JointKind, target: Uuid) -> Self {
        Self {
            kind,
            target,
            anchor: [0.; 2],
            target_anchor: [0.; 2],
            axis: default_axis(),
            distance: default_distance(),
            contacts_enabled: false,
        }
    }

    pub(crate) fn validate(
        &self,
        owner: &Entity,
        entities: &BTreeMap<Uuid, &Entity>,
        version: PhysicsVersion,
    ) -> Result<(), &'static str> {
        if version != PhysicsVersion::V2 {
            return Err("requires physics v2");
        }
        let target = entities
            .get(&self.target)
            .ok_or("target must be in the same scene")?;
        endpoints(owner, target)?;
        if persistent(entities, owner.id) || persistent(entities, self.target) {
            return Err("cannot connect a persistent body");
        }
        for (vector, error) in [
            (self.anchor, "anchor must be in -10000..=10000"),
            (
                self.target_anchor,
                "target_anchor must be in -10000..=10000",
            ),
            (self.axis, "axis must be in -10000..=10000"),
        ] {
            if !vector.iter().all(|v| (-10000.0..=10000.).contains(v)) {
                return Err(error);
            }
        }
        let [x, y] = self.axis;
        if x * x + y * y < 0.001 * 0.001 {
            return Err("axis must have length at least 0.001");
        }
        if !(0.001..=10000.).contains(&self.distance) {
            return Err("distance must be in 0.001..=10000");
        }
        Ok(())
    }
}

impl Project {
    /// Whether the current scene may connect these bodies, replacing the owner's
    /// previous joint if present. Used by target pickers before committing an edit.
    pub fn can_joint(&self, owner: &Entity, target: &Entity) -> bool {
        self.joint_targets(owner)
            .any(|candidate| candidate.id == target.id)
    }

    /// All valid targets in scene order for adding or editing the owner's joint.
    pub fn joint_targets<'a>(&'a self, owner: &'a Entity) -> impl Iterator<Item = &'a Entity> + 'a {
        let entities = &self.scene.entities;
        // A child of a persistent group moves between worlds with that group. Index
        // the ancestry once per picker, and only for scenes with persistent roots.
        let nodes = entities.iter().any(|e| e.gameplay.persist).then(|| {
            entities
                .iter()
                .map(|e| (e.id, e))
                .collect::<BTreeMap<_, _>>()
        });
        let reserved = move |id| nodes.as_ref().is_some_and(|nodes| persistent(nodes, id));
        let eligible = self.settings.physics.version == PhysicsVersion::V2
            && !self
                .flow
                .additive
                .iter()
                .any(|set| set.scenes.contains(&self.scene.id))
            && entities.iter().any(|e| e.id == owner.id)
            && !reserved(owner.id);
        entities.iter().filter(move |target| {
            eligible && endpoints(owner, target).is_ok() && !reserved(target.id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Body, CombineRule, Prefab, prefab};

    fn level() -> Project {
        let mut project = Project::new("Mechanism".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = PhysicsVersion::V2;
        let mut support = Entity::sprite("Support", [0.; 3], [1.; 3], [1.; 4]);
        support.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        let mut weight = Entity::sprite("Weight", [0., -1., 0.], [1.; 3], [1.; 4]);
        weight.body = Some(Body::default());
        weight.joint = Some(Joint2D::new(JointKind::Distance, support.id));
        project.scene.entities.extend([weight, support]);
        project.validate().unwrap();
        project
    }

    #[test]
    fn joint_references_survive_file_and_flat_edits_and_follow_target_deletion() {
        let mut project = level();
        let owner = &project.scene.entities[0];
        let target = project.scene.entities[1].id;
        let file = serde_json::to_value(owner).unwrap();
        assert_eq!(
            file["components"]["mir.joint"],
            serde_json::json!({"kind":"distance", "target":target})
        );
        assert!(file.get("joint").is_none());
        assert_eq!(serde_json::from_value::<Entity>(file).unwrap(), *owner);
        let mut references = Vec::new();
        crate::native::references(owner, &mut |id| references.push(id));
        assert_eq!(references, [target]);
        for kind in ["revolute", "prismatic", "fixed", "distance"] {
            let mut flat = owner.flat_document();
            flat["joint"]["kind"] = kind.into();
            let edited = Entity::from_flat_document(flat.clone()).unwrap();
            assert_eq!(edited.flat_document(), flat);
            assert_eq!(edited.joint.unwrap().target, target);
        }
        project
            .scene
            .delete_with_references([target].into(), &project.components)
            .unwrap();
        assert_eq!(project.scene.entities.len(), 1);
        assert!(project.scene.entities[0].joint.is_none());
        project.validate().unwrap();
    }

    #[test]
    fn picker_and_validation_agree_on_joint_endpoints() {
        let project = level();
        let check = |project: &Project, allowed| {
            let [a, b] = &project.scene.entities[..2] else {
                unreachable!()
            };
            assert_eq!(project.can_joint(a, b), allowed);
            let result = project.validate();
            assert_eq!(result.is_ok(), allowed, "{result:?}");
        };
        for kind in [BodyKind::Static, BodyKind::Kinematic, BodyKind::Dynamic] {
            let mut case = project.clone();
            case.scene.entities[1].body.as_mut().unwrap().kind = kind;
            check(&case, true);
        }
        let mut case = project.clone();
        case.settings.physics.version = PhysicsVersion::V1;
        check(&case, false);
        let mut case = project.clone();
        case.scene.entities[1].body = None;
        check(&case, false);
        let mut case = project.clone();
        case.scene.entities[0].body.as_mut().unwrap().kind = BodyKind::Static;
        check(&case, false);
        for index in 0..2 {
            let mut case = project.clone();
            case.scene.entities[1].body = Some(Body::default());
            case.scene.entities[index].player_controller = Some(Default::default());
            check(&case, false);
            let mut case = project.clone();
            case.scene.entities[index].gameplay.persist = true;
            check(&case, false);
            let mut case = project.clone();
            case.scene.entities[index].gameplay.spawn_capacity = 1;
            check(&case, false);
        }
        let mut case = project.clone();
        let owner = case.scene.entities[0].id;
        case.scene.entities[1].body = Some(Body::default());
        case.scene.entities[1].joint = Some(Joint2D::new(JointKind::Fixed, owner));
        check(&case, false);
        let mut case = project.clone();
        let base = Project::new("Base".into(), "empty").unwrap().scene;
        case.flow.additive.push(crate::authoring::AdditiveSet {
            base: base.id,
            scenes: vec![case.scene.id],
        });
        case.flow.scenes.push(base);
        check(&case, false);
        for target in [owner, Uuid::new_v4()] {
            let mut case = project.clone();
            case.scene.entities[0].joint.as_mut().unwrap().target = target;
            assert!(case.validate().unwrap_err().contains("mir.joint"));
        }
        let mut case = project;
        case.scene.entities[0].joint.as_mut().unwrap().axis = [0.; 2];
        assert!(case.validate().unwrap_err().contains("axis"));
    }

    #[test]
    fn prefab_joint_remaps_both_nodes_and_forgets_a_removed_target_override() {
        let mut project = level();
        let mut group = Entity::empty("Group", [0.; 3]);
        group.group = true;
        let mut nodes = std::mem::take(&mut project.scene.entities);
        for child in &mut nodes {
            child.parent = Some(group.id);
        }
        nodes.insert(0, group);
        let source = Prefab {
            id: Uuid::new_v4(),
            name: "Hanger".into(),
            max_instances: 0,
            entities: nodes,
        };
        let mut other = source.clone();
        other.id = Uuid::new_v4();
        other.name = "Other".into();
        other.entities.remove(1);
        for prefab in [&source, &other] {
            let instance = prefab::materialize(
                prefab,
                Uuid::new_v4(),
                prefab.entities[0].transform.clone(),
                None,
                &project.components,
            )
            .unwrap();
            project.scene.entities.extend(instance);
            project.prefabs.insert(prefab.id, prefab.clone());
        }
        project.validate().unwrap();
        project.prefabs.get_mut(&source.id).unwrap().max_instances = 1;
        assert!(project.validate().unwrap_err().contains("mir.joint"));
        project.prefabs.get_mut(&source.id).unwrap().max_instances = 0;
        let placed = &mut project.scene.entities;
        assert_ne!(placed[2].id, source.entities[2].id);
        assert_eq!(placed[1].joint.unwrap().target, placed[2].id);
        let external = placed[4].id;
        placed[1].joint.as_mut().unwrap().target = external;
        prefab::record_overrides(placed, &project.prefabs, &project.components, 1);
        assert_eq!(
            placed[1].prefab.as_ref().unwrap().overrides,
            ["/joint/target"]
        );
        project.validate().unwrap();
        // The external target inherits persistence from its root group.
        project.scene.entities[3].gameplay.persist = true;
        assert!(!project.can_joint(&project.scene.entities[1], &project.scene.entities[4]));
        assert!(project.validate().unwrap_err().contains("persistent body"));
        project.scene.entities[3].gameplay.persist = false;
        project.prefabs.get_mut(&other.id).unwrap().entities.pop();
        prefab::resync(&mut project, other.id).unwrap();
        assert!(project.scene.entities[1].joint.is_none());
        prefab::resync(&mut project, source.id).unwrap();
        assert!(project.scene.entities[1].joint.is_none());
        project.validate().unwrap();
    }

    #[test]
    fn body_and_gravity_defaults_keep_existing_documents_and_validate_custom_values() {
        let mut project = level();
        project.scene.entities[0].joint = None;
        let original = serde_json::to_value(&project).unwrap();
        let body = &original["scene"]["entities"][0]["body"];
        for key in [
            "mass",
            "lock_rotation",
            "friction_combine",
            "restitution_combine",
        ] {
            assert!(body.get(key).is_none());
        }
        assert_eq!(
            original["settings"]["physics"],
            serde_json::json!({"version":"v2"})
        );
        assert_eq!(
            serde_json::from_value::<Project>(original).unwrap(),
            project
        );
        for gravity in [
            [f32::NAN, 0.],
            [0., f32::INFINITY],
            [1001., 0.],
            [0., -1001.],
        ] {
            project.settings.physics.gravity = gravity;
            assert!(project.validate().unwrap_err().contains("gravity"));
        }
        project.settings.physics.gravity = [-1000., 1000.];
        project.validate().unwrap();
        project.settings.physics.version = PhysicsVersion::V1;
        assert!(project.validate().unwrap_err().contains("gravity"));
        project.settings.physics.gravity = crate::DEFAULT_GRAVITY;
        project.validate().unwrap();
        for (key, value) in [
            ("mass", serde_json::json!(1.)),
            ("lock_rotation", serde_json::json!(true)),
            ("friction_combine", serde_json::json!("average")),
            ("restitution_combine", serde_json::json!("multiply")),
        ] {
            let mut body = serde_json::to_value(Body::default()).unwrap();
            body[key] = value;
            project.scene.entities[0].body = Some(serde_json::from_value(body).unwrap());
            assert!(
                project.validate().unwrap_err().contains("physics v2"),
                "{key}"
            );
        }
        let custom = Body {
            mass: Some(0.5),
            lock_rotation: true,
            friction_combine: CombineRule::Multiply,
            restitution_combine: CombineRule::Min,
            ..Default::default()
        };
        project.scene.entities[0].body = Some(custom.clone());
        project.settings.physics.version = PhysicsVersion::V2;
        project.settings.physics.gravity = [1., 2.];
        project.validate().unwrap();
        let bytes = serde_json::to_vec(&project).unwrap();
        assert_eq!(serde_json::from_slice::<Project>(&bytes).unwrap(), project);
        for mass in [0., -0.5, 10001., f32::NAN, f32::INFINITY] {
            project.scene.entities[0].body.as_mut().unwrap().mass = Some(mass);
            assert!(project.validate().unwrap_err().contains("mass"));
        }
        project.scene.entities[0].body = Some(Body {
            angular_velocity: 1.,
            ..custom.clone()
        });
        assert!(project.validate().unwrap_err().contains("angular_velocity"));
        project.scene.entities[0].body = Some(custom);
        project.scene.entities[0].player_controller = Some(Default::default());
        assert!(
            project
                .validate()
                .unwrap_err()
                .contains("player controller")
        );
        project.scene.entities[0].player_controller = None;
        for kind in [BodyKind::Kinematic, BodyKind::Static] {
            project.scene.entities[0].body.as_mut().unwrap().kind = kind;
            assert!(project.validate().unwrap_err().contains("dynamic body"));
        }
    }
}
