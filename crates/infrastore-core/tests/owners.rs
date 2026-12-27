//! Tests for the optional registry of owners: what a store that requires owners
//! checks, and that a store that does not is unaffected.

use chrono::{Duration, TimeZone, Utc};
use infrastore_core::{
    CatalogMode, Features, ListFilter, Owner, OwnerCategory, ParentChildAssociation,
    ParentChildFilter, SingleTimeSeries, Store, SupplementalAttributeAssociation,
    SupplementalAttributeFilter, TimeSeriesData, TimeSeriesError, TypedArray,
};

fn owner(id: i64, owner_type: &str, name: Option<&str>, references: &[(&str, i64)]) -> Owner {
    Owner {
        id,
        category: OwnerCategory::Component,
        owner_type: owner_type.into(),
        name: name.map(Into::into),
        references: references.iter().map(|(f, i)| ((*f).into(), *i)).collect(),
    }
}

fn attribute(id: i64) -> Owner {
    Owner {
        category: OwnerCategory::SupplementalAttribute,
        ..owner(id, "Outage", None, &[])
    }
}

/// A generator (3) on a bus (1), another bus (2), and an attribute (4). The generator
/// comes first, so its reference is to an owner later in the batch.
fn registered() -> Store {
    let mut store = Store::create(None, true).unwrap();
    store.require_owners().unwrap();
    store
        .register_owners(&[
            owner(3, "Generator", Some("g"), &[("bus", 1)]),
            owner(1, "Bus", Some("b1"), &[]),
            owner(2, "Bus", Some("b2"), &[]),
            attribute(4),
        ])
        .unwrap();
    store
}

fn add_series(store: &mut Store, id: i64, value: f64) -> Result<(), TimeSeriesError> {
    add_series_as(store, id, "Generator", value)
}

fn add_series_as(
    store: &mut Store,
    id: i64,
    owner_type: &str,
    value: f64,
) -> Result<(), TimeSeriesError> {
    let start = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
    let values = TypedArray::from_f64(vec![2], &[value, 1.0]);
    let series = SingleTimeSeries::new(start, Duration::hours(1), values, "load");
    let data = TimeSeriesData::SingleTimeSeries(series);
    let category = OwnerCategory::Component;
    store
        .add_time_series(id, owner_type, category, data, Features::new())
        .map(|_| ())
}

fn attach(component_id: i64, attribute_id: i64) -> SupplementalAttributeAssociation {
    SupplementalAttributeAssociation {
        component_id,
        component_type: "Generator".into(),
        attribute_id,
        attribute_type: "Outage".into(),
        id: None,
    }
}

fn edge(parent_id: i64, child_id: i64) -> ParentChildAssociation {
    ParentChildAssociation {
        parent_id,
        parent_type: "Generator".into(),
        child_id,
        child_type: "Bus".into(),
        id: None,
    }
}

fn message<T>(result: Result<T, TimeSeriesError>) -> String {
    result.err().expect("an error").to_string()
}

#[test]
fn a_store_without_owners_checks_nothing() {
    let mut store = Store::create(None, true).unwrap();
    add_series(&mut store, 99, 1.0).unwrap();
    store
        .add_supplemental_attribute_association(attach(99, 98))
        .unwrap();
    store.add_parent_child_association(edge(99, 97)).unwrap();
    assert_eq!(store.max_owner_id().unwrap(), None);
    assert!(!store.requires_owners().unwrap());
    // It has no registry: one that checks nothing would only look safe.
    let bus = owner(1, "Bus", None, &[]);
    assert!(message(store.register_owners(&[bus])).contains("does not require owners"));
    // And it is too late to ask for one.
    assert!(message(store.require_owners()).contains("already has time series or associations"));
    assert!(!store.requires_owners().unwrap());
}

#[test]
fn requiring_owners_is_decided_once_outside_a_transaction() {
    let mut store = Store::create(None, true).unwrap();
    store.begin_transaction().unwrap();
    assert!(message(store.require_owners()).contains("inside a transaction"));
    store.rollback_transaction().unwrap();
    assert!(!store.requires_owners().unwrap());

    store.require_owners().unwrap();
    store.require_owners().unwrap();
    assert!(store.requires_owners().unwrap());
    // With no owner registered yet, every owner id is refused.
    assert!(matches!(
        add_series(&mut store, 1, 1.0),
        Err(TimeSeriesError::UnregisteredOwner(_))
    ));
}

#[test]
fn time_series_and_associations_need_registered_owners() {
    let mut store = registered();
    add_series(&mut store, 3, 1.0).unwrap();
    store
        .add_supplemental_attribute_association(attach(3, 4))
        .unwrap();
    store.add_parent_child_association(edge(3, 1)).unwrap();

    let unregistered = |r: Result<(), TimeSeriesError>| {
        assert!(
            matches!(r, Err(TimeSeriesError::UnregisteredOwner(_))),
            "{r:?}"
        );
    };
    unregistered(add_series(&mut store, 99, 1.0));
    // An attribute is registered, but not as a component.
    unregistered(add_series(&mut store, 4, 1.0));
    unregistered(
        store
            .add_supplemental_attribute_association(attach(3, 1))
            .map(drop),
    );
    unregistered(store.add_parent_child_association(edge(3, 99)).map(drop));
    let component = OwnerCategory::Component;
    unregistered(store.replace_owner(3, 99, component).map(drop));
    unregistered(
        store
            .replace_supplemental_attribute_component_id(3, 99)
            .map(drop),
    );
    unregistered(store.replace_parent_child_component_id(1, 99).map(drop));
    assert_eq!(store.replace_owner(3, 1, component).unwrap(), 1);
    // The older meaning of a constraint failure still comes through.
    add_series(&mut store, 3, 2.0).unwrap();
    assert!(matches!(
        add_series(&mut store, 3, 2.0),
        Err(TimeSeriesError::DuplicateTimeSeries)
    ));
}

#[test]
fn a_type_must_be_the_registered_one() {
    let mut store = registered();
    let unregistered = |r: Result<(), TimeSeriesError>| {
        assert!(
            matches!(r, Err(TimeSeriesError::UnregisteredOwner(_))),
            "{r:?}"
        );
    };
    // Each id is registered in the right category; only the type is wrong.
    unregistered(add_series_as(&mut store, 3, "Load", 1.0));
    let mut link = attach(3, 4);
    link.component_type = "Load".into();
    unregistered(store.add_supplemental_attribute_association(link).map(drop));
    let mut link = attach(3, 4);
    link.attribute_type = "Geometry".into();
    unregistered(store.add_supplemental_attribute_association(link).map(drop));
    let mut link = edge(3, 1);
    link.parent_type = "Load".into();
    unregistered(store.add_parent_child_association(link).map(drop));
    let mut link = edge(3, 1);
    link.child_type = "Area".into();
    unregistered(store.add_parent_child_association(link).map(drop));
}

/// Rows that move to an owner of another type take its type, also when it has
/// no rows of its own to take it from.
#[test]
fn moved_rows_take_the_registered_type() {
    let mut store = registered();
    add_series(&mut store, 3, 1.0).unwrap();
    store
        .add_supplemental_attribute_association(attach(3, 4))
        .unwrap();
    store.add_parent_child_association(edge(3, 1)).unwrap();

    let component = OwnerCategory::Component;
    assert_eq!(store.replace_owner(3, 2, component).unwrap(), 1);
    assert_eq!(
        store
            .replace_supplemental_attribute_component_id(3, 2)
            .unwrap(),
        1
    );
    assert_eq!(store.replace_parent_child_component_id(3, 2).unwrap(), 1);

    let series = store.list_metadata(ListFilter::new()).unwrap();
    assert_eq!((series[0].owner_id, &*series[0].owner_type), (2, "Bus"));
    let attached = store
        .list_supplemental_attribute_associations(&SupplementalAttributeFilter::default())
        .unwrap();
    assert_eq!(
        (attached[0].component_id, &*attached[0].component_type),
        (2, "Bus")
    );
    let edges = store
        .list_parent_child_associations(&ParentChildFilter::default())
        .unwrap();
    assert_eq!((edges[0].parent_id, &*edges[0].parent_type), (2, "Bus"));
}

#[test]
fn registering_is_all_or_none_and_says_what_is_wrong() {
    let mut store = registered();
    let fresh = owner(10, "Bus", Some("b10"), &[]);
    let mut fails = |bad: Owner, expected: &str| {
        assert_eq!(
            message(store.register_owners(&[fresh.clone(), bad])),
            expected
        );
        assert_eq!(store.get_owner(10).unwrap(), None);
    };
    fails(
        owner(3, "Bus", Some("x"), &[]),
        "owner conflict: Bus \"x\": id 3 is already in use",
    );
    fails(
        owner(11, "Bus", Some("b1"), &[]),
        "owner conflict: Bus \"b1\": the name is already in use",
    );
    fails(
        owner(11, "Arc", None, &[("from", 1), ("to", 99)]),
        "unregistered owner: Arc 11: to is 99, which is not registered",
    );
    // The same name in another type, no name twice, and one id listed twice.
    let circuits = &[("circuits", 1), ("circuits", 1)];
    let ok = [
        owner(20, "Area", Some("b1"), &[]),
        owner(21, "Arc", None, circuits),
        owner(22, "Arc", None, &[("self", 22)]),
    ];
    store.register_owners(&ok).unwrap();
    assert_eq!(store.max_owner_id().unwrap(), Some(22));
    store.remove_owner(22).unwrap();
}

#[test]
fn an_update_replaces_the_name_and_references_or_nothing() {
    let mut store = registered();
    let new = owner(3, "Generator", Some("g2"), &[("bus", 2)]);
    store.update_owner(&new).unwrap();
    assert_eq!(store.get_owner(3).unwrap(), Some(new.clone()));
    store.remove_owner(1).unwrap();

    let bad = owner(3, "Generator", Some("g3"), &[("bus", 1)]);
    assert!(message(store.update_owner(&bad)).contains("bus is 1, which is not registered"));
    assert_eq!(store.get_owner(3).unwrap(), Some(new));
    let other_type = owner(3, "Load", Some("g"), &[]);
    assert!(message(store.update_owner(&other_type)).contains("there is no Load with id 3"));
}

#[test]
fn removing_takes_what_belongs_to_the_owner_and_only_that() {
    let mut store = registered();
    add_series(&mut store, 3, 1.0).unwrap();
    // The same values: one stored array with two owners.
    add_series_as(&mut store, 1, "Bus", 1.0).unwrap();
    store
        .add_supplemental_attribute_association(attach(3, 4))
        .unwrap();
    store.add_parent_child_association(edge(3, 1)).unwrap();
    assert_eq!(
        message(store.remove_owner(1)),
        "owner conflict: Generator 3 refers to 1 in its field bus"
    );

    store.remove_owner(3).unwrap();
    assert_eq!(store.get_owner(3).unwrap(), None);
    let left = store.list_metadata(ListFilter::new()).unwrap();
    assert_eq!(left.iter().map(|m| m.owner_id).collect::<Vec<_>>(), [1]);
    assert_eq!(store.num_distinct_arrays().unwrap(), 1);
    assert!(store.verify_integrity().unwrap().ok());
    let attached = SupplementalAttributeFilter::default();
    assert!(
        !store
            .has_supplemental_attribute_association(&attached)
            .unwrap()
    );
    assert!(
        !store
            .has_parent_child_association(&ParentChildFilter::default())
            .unwrap()
    );
    store.remove_owner(1).unwrap();
    assert_eq!(store.num_distinct_arrays().unwrap(), 0);
    assert!(message(store.remove_owner(1)).contains("there is no owner with id 1"));
}

#[test]
fn a_rollback_restores_a_removed_owner() {
    let mut store = registered();
    add_series(&mut store, 3, 1.0).unwrap();
    store.begin_transaction().unwrap();
    store.remove_owner(3).unwrap();
    store.rollback_transaction().unwrap();
    assert_eq!(store.get_owner(3).unwrap().unwrap().references.len(), 1);
    assert_eq!(store.list_metadata(ListFilter::new()).unwrap().len(), 1);
    assert!(store.verify_integrity().unwrap().ok());
}

/// Every way to open a catalog that requires owners enforces foreign keys.
#[test]
fn owners_survive_a_save_and_are_still_checked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.h5");
    let mut store = registered();
    assert!(!store.is_empty().unwrap(), "owners are content");
    store.persist_to(&path).unwrap();
    drop(store);
    for catalog in [CatalogMode::Attached, CatalogMode::InMemory] {
        let mut store = Store::open_with_catalog(&path, false, catalog).unwrap();
        assert!(store.requires_owners().unwrap());
        assert_eq!(store.get_owner(3).unwrap().unwrap().references.len(), 1);
        let bad = owner(30, "Generator", None, &[("bus", 99)]);
        assert!(message(store.register_owners(&[bad])).contains("bus is 99"));
        assert!(add_series(&mut store, 99, 1.0).is_err());
        assert!(store.remove_owner(1).is_err());
    }
    let mut store = Store::open(&path, true).unwrap();
    assert_eq!(store.max_owner_id().unwrap(), Some(4));
    assert!(matches!(
        store.remove_owner(3),
        Err(TimeSeriesError::ReadOnlyStore)
    ));
}
