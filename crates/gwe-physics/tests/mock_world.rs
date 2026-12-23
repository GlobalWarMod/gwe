//! Verifies that the `gwe-physics` contract is self-sufficient and object safe:
//! a trivial in-memory backend implements it without any engine library and the tests
//! drive it purely through `dyn PhysicsWorld`.

use std::collections::HashMap;

use gwe_physics::*;

#[derive(Default)]
struct MockWorld {
    gravity: Vec3,
    bodies: HashMap<BodyId, (BodyDesc, Transform)>,
    characters: HashMap<CharacterId, (CharacterControllerDesc, Vec3, bool)>,
    next_body: u32,
    next_character: u32,
    steps: u64,
}

impl PhysicsWorld for MockWorld {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: "mock",
            parallel: false,
            deterministic: true,
            max_bodies: 1024,
            trimesh: false,
            character_controller: true,
            joints: false,
        }
    }

    fn add_body(&mut self, desc: &BodyDesc) -> Result<BodyId, PhysicsError> {
        desc.validate()?;
        let id = BodyId(self.next_body);
        self.next_body += 1;
        self.bodies
            .insert(id, (desc.clone(), Transform::new(desc.position, desc.rotation)));
        Ok(id)
    }

    fn remove_body(&mut self, id: BodyId) -> Result<(), PhysicsError> {
        self.bodies.remove(&id).map(|_| ()).ok_or(PhysicsError::InvalidBody(id))
    }

    fn body_kind(&self, id: BodyId) -> Option<BodyKind> {
        self.bodies.get(&id).map(|(d, _)| d.kind)
    }

    fn body_transform(&self, id: BodyId) -> Option<Transform> {
        self.bodies.get(&id).map(|(_, t)| *t)
    }

    fn set_body_transform(&mut self, id: BodyId, transform: Transform) -> Result<(), PhysicsError> {
        if !transform.is_finite() {
            return Err(PhysicsError::InvalidArgument("transform must be finite"));
        }
        let e = self.bodies.get_mut(&id).ok_or(PhysicsError::InvalidBody(id))?;
        e.1 = transform;
        Ok(())
    }

    fn set_body_next_kinematic_transform(
        &mut self,
        id: BodyId,
        transform: Transform,
    ) -> Result<(), PhysicsError> {
        self.set_body_transform(id, transform)
    }

    fn body_velocity(&self, id: BodyId) -> Option<Velocity> {
        self.bodies.get(&id).map(|_| Velocity {
            linear: Vec3::ZERO,
            angular: Vec3::ZERO,
        })
    }

    fn set_body_velocity(&mut self, id: BodyId, _velocity: Velocity) -> Result<(), PhysicsError> {
        if self.bodies.contains_key(&id) {
            Ok(())
        } else {
            Err(PhysicsError::InvalidBody(id))
        }
    }

    fn apply_impulse(&mut self, id: BodyId, _impulse: Vec3) -> Result<(), PhysicsError> {
        if self.bodies.contains_key(&id) {
            Ok(())
        } else {
            Err(PhysicsError::InvalidBody(id))
        }
    }

    fn gravity(&self) -> Vec3 {
        self.gravity
    }

    fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError> {
        if !gravity.is_finite() {
            return Err(PhysicsError::InvalidArgument("gravity must be finite"));
        }
        self.gravity = gravity;
        Ok(())
    }

    fn step(&mut self, _dt: f32) {
        self.steps += 1;
    }

    fn create_character(
        &mut self,
        desc: &CharacterControllerDesc,
    ) -> Result<CharacterId, PhysicsError> {
        desc.validate()?;
        let id = CharacterId(self.next_character);
        self.next_character += 1;
        self.characters.insert(id, (desc.clone(), desc.position, false));
        Ok(id)
    }

    fn remove_character(&mut self, id: CharacterId) -> Result<(), PhysicsError> {
        self.characters
            .remove(&id)
            .map(|_| ())
            .ok_or(PhysicsError::InvalidCharacter(id))
    }

    fn character_position(&self, id: CharacterId) -> Option<Vec3> {
        self.characters.get(&id).map(|(_, p, _)| *p)
    }

    fn character_grounded(&self, id: CharacterId) -> Option<bool> {
        self.characters.get(&id).map(|(_, _, g)| *g)
    }

    fn set_character_position(
        &mut self,
        id: CharacterId,
        position: Vec3,
    ) -> Result<(), PhysicsError> {
        if !position.is_finite() {
            return Err(PhysicsError::InvalidArgument("position must be finite"));
        }
        let e = self
            .characters
            .get_mut(&id)
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        e.1 = position;
        Ok(())
    }

    fn move_character(
        &mut self,
        id: CharacterId,
        desired_velocity: Vec3,
        dt: f32,
    ) -> Result<MoveResult, PhysicsError> {
        if !dt.is_finite() || dt <= 0.0 {
            return Err(PhysicsError::InvalidArgument("dt must be finite and > 0"));
        }
        if !desired_velocity.is_finite() {
            return Err(PhysicsError::InvalidArgument("desired velocity must be finite"));
        }
        let e = self
            .characters
            .get_mut(&id)
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        let translation = desired_velocity * dt;
        e.1 += translation;
        e.2 = true;
        Ok(MoveResult {
            translation,
            velocity: desired_velocity,
            grounded: true,
            sliding_down_slope: false,
            collisions: Vec::new(),
        })
    }

    fn jump_character(&mut self, id: CharacterId) -> Result<bool, PhysicsError> {
        let e = self
            .characters
            .get_mut(&id)
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        Ok(std::mem::replace(&mut e.2, false))
    }

    fn cast_ray(&self, _origin: Vec3, _direction: Vec3, _max_distance: f32) -> RaycastResult {
        RaycastResult::miss()
    }

    fn cast_ray_excluding(
        &self,
        _origin: Vec3,
        _direction: Vec3,
        _max_distance: f32,
        _exclude_body: Option<BodyId>,
        _exclude_character: Option<CharacterId>,
    ) -> RaycastResult {
        RaycastResult::miss()
    }

    fn overlap_sphere(&self, _center: Vec3, _radius: f32) -> Vec<BodyId> {
        Vec::new()
    }

    fn body_count(&self) -> usize {
        self.bodies.len()
    }

    fn stats(&self) -> WorldStats {
        WorldStats {
            bodies: self.bodies.len() as u32,
            colliders: self.bodies.len() as u32,
            characters: self.characters.len() as u32,
            steps: self.steps,
        }
    }
}

/// Generic driver: works through the trait object only.
fn drive(world: &mut dyn PhysicsWorld) -> Result<(BodyId, CharacterId), PhysicsError> {
    let cube = world.add_body(
        &BodyDesc::dynamic(ColliderShape::cuboid(0.5, 0.5, 0.5))
            .at(Vec3::new(0.0, 3.0, 0.0))
            .with_mass(10.0),
    )?;
    let ch = world.create_character(&CharacterControllerDesc::human(Vec3::new(0.0, 1.0, 0.0)))?;
    for _ in 0..10 {
        world.move_character(ch, Vec3::new(1.0, 0.0, 0.0), 1.0 / 60.0)?;
        world.step(1.0 / 60.0);
    }
    Ok((cube, ch))
}

#[test]
fn mock_implements_contract_through_dyn_trait() {
    let mut world: Box<dyn PhysicsWorld> = Box::new(MockWorld::default());
    assert_eq!(world.gravity(), Vec3::ZERO);
    world.set_gravity(Vec3::new(0.0, -9.81, 0.0)).unwrap();
    assert_eq!(world.capabilities().backend, "mock");

    let (cube, ch) = drive(world.as_mut()).unwrap();
    assert_eq!(world.body_kind(cube), Some(BodyKind::Dynamic));
    assert!(world.body_transform(cube).unwrap().is_finite());
    assert!(world.body_velocity(cube).is_some());
    assert!(world.character_position(ch).unwrap().x > 0.1);
    assert_eq!(world.character_grounded(ch), Some(true));
    assert!(world.jump_character(ch).unwrap());
    assert!(!world.jump_character(ch).unwrap());
    assert!(!world.cast_ray(Vec3::ZERO, Vec3::X, 10.0).hit);
    assert!(world.overlap_sphere(Vec3::ZERO, 1.0).is_empty());

    // Fallible operations return errors by value.
    let missing = BodyId(42);
    assert_eq!(world.remove_body(missing), Err(PhysicsError::InvalidBody(missing)));
    assert_eq!(world.body_transform(missing), None);
    let missing_ch = CharacterId(42);
    assert_eq!(world.remove_character(missing_ch), Err(PhysicsError::InvalidCharacter(missing_ch)));
    assert!(matches!(
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(f32::NAN))),
        Err(PhysicsError::InvalidShape(_))
    ));

    let stats = world.stats();
    assert_eq!(stats.bodies, 1);
    assert_eq!(stats.characters, 1);
    assert_eq!(stats.steps, 10);
    assert_eq!(world.body_count(), 1);

    world.remove_character(ch).unwrap();
    world.remove_body(cube).unwrap();
    assert_eq!(world.stats().bodies, 0);
}

#[test]
fn contract_types_are_plain_values() {
    // Sizes/layout: POD math shared across FFI/plugin boundaries.
    assert_eq!(std::mem::size_of::<Vec3>(), 12);
    assert_eq!(std::mem::size_of::<Quat>(), 16);
    assert_eq!(std::mem::size_of::<Transform>(), 28);
    assert_eq!(std::mem::size_of::<BodyId>(), 4);
    assert_eq!(std::mem::size_of::<CharacterId>(), 4);
    // Miss result is a const and all-zero-ish value.
    let miss = RaycastResult::miss();
    assert!(!miss.hit && miss.body.is_none() && miss.character.is_none() && miss.distance == 0.0);
}

#[test]
fn default_batch_impl_matches_single_moves() {
    // The trait's default `move_characters_batch` must behave like a loop over
    // `move_character`: same translations and grounded flags, per-entry errors for unknown
    // ids, whole-call errors for invalid arguments.
    let mut world: Box<dyn PhysicsWorld> = Box::new(MockWorld::default());
    world.set_gravity(Vec3::new(0.0, -9.81, 0.0)).unwrap();
    let a = world
        .create_character(&CharacterControllerDesc::human(Vec3::new(0.0, 1.0, 0.0)))
        .unwrap();
    let b = world
        .create_character(&CharacterControllerDesc::human(Vec3::new(5.0, 1.0, 0.0)))
        .unwrap();
    let bogus = CharacterId(4242);
    let dt = 1.0 / 60.0;
    let requests = [
        CharacterMoveRequest::new(a, Vec3::new(1.0, 0.0, 0.0)),
        CharacterMoveRequest::new(bogus, Vec3::X),
        CharacterMoveRequest::new(b, Vec3::new(0.0, 0.0, 2.0)),
    ];
    let out = world.move_characters_batch(&requests, dt).unwrap();
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].character, a);
    assert_eq!(out[0].error, None);
    assert_eq!(out[1].error, Some(PhysicsError::InvalidCharacter(bogus)));
    assert_eq!(out[2].error, None);
    assert!((out[0].translation - Vec3::new(1.0, 0.0, 0.0) * dt).length() < 1e-6);
    assert!(out[0].grounded);
    assert_eq!(out[0].collision_count, 0);
    assert!(out[0].collisions().is_empty());
    assert!((world.character_position(a).unwrap() - out[0].position).length() < 1e-6);

    // Invalid dt / velocity fail the whole call and move nothing.
    let before = world.character_position(a).unwrap();
    assert!(matches!(
        world.move_characters_batch(&requests, 0.0),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(
        world.move_characters_batch(&[CharacterMoveRequest::new(a, Vec3::new(f32::NAN, 0.0, 0.0))], dt),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!((world.character_position(a).unwrap() - before).length() < 1e-6);
    // Nothing to do is not an error.
    assert!(world.move_characters_batch(&[], dt).unwrap().is_empty());
}

#[test]
fn controller_desc_mode_and_iterations_are_validated() {
    let d = CharacterControllerDesc::human(Vec3::new(0.0, 1.0, 0.0));
    assert_eq!(d.mode, ControllerMode::Full);
    assert!(d.max_slide_iterations >= 1);
    let fast = d.clone().with_mode(ControllerMode::Fast);
    assert_eq!(fast.mode, ControllerMode::Fast);
    assert!(fast.validate().is_ok());
    assert!(d.clone().with_max_slide_iterations(0).validate().is_err());
    assert!(d.clone().with_max_slide_iterations(17).validate().is_err());
    assert!(d.clone().with_max_slide_iterations(8).validate().is_ok());
}
