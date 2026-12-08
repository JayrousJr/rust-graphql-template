//! The Rust schema and the NestJS template's schema in
//! contract/schema.graphql must have exactly the same types, fields and
//! signatures, so a frontend can switch between the two backends.

use std::collections::BTreeMap;

use async_graphql::parser::parse_schema;
use async_graphql::parser::types::{TypeKind, TypeSystemDefinition};
use rust_graphql_template::graphql::build_schema;

type Fields = BTreeMap<String, BTreeMap<String, String>>;

fn fields_of(sdl: &str) -> Fields {
    let document = parse_schema(sdl).expect("valid SDL");
    let mut types = Fields::new();

    for definition in document.definitions {
        let TypeSystemDefinition::Type(ty) = definition else {
            continue;
        };
        let ty = ty.node;
        let fields = match ty.kind {
            TypeKind::Object(o) => o
                .fields
                .into_iter()
                .map(|f| {
                    let f = f.node;
                    // Arguments are passed by name, so their order is not part of the contract.
                    let mut args = f
                        .arguments
                        .iter()
                        .map(|a| format!("{}: {}", a.node.name.node, a.node.ty.node))
                        .collect::<Vec<_>>();
                    args.sort();
                    let args = args.join(", ");
                    (
                        f.name.node.to_string(),
                        format!("({args}) -> {}", f.ty.node),
                    )
                })
                .collect(),
            TypeKind::InputObject(i) => i
                .fields
                .into_iter()
                .map(|f| (f.node.name.node.to_string(), f.node.ty.node.to_string()))
                .collect(),
            TypeKind::Enum(e) => e
                .values
                .into_iter()
                .map(|v| (v.node.value.node.to_string(), String::new()))
                .collect(),
            _ => BTreeMap::new(),
        };
        types.insert(ty.name.node.to_string(), fields);
    }
    types
}

#[test]
fn rust_schema_matches_the_nestjs_contract() {
    let ours = fields_of(&build_schema(true).sdl());
    let contract = fields_of(include_str!("../contract/schema.graphql"));

    assert!(
        ours.contains_key("Query"),
        "the Rust schema parsed to nothing"
    );

    let mut mismatches = Vec::new();
    for (type_name, fields) in &ours {
        let Some(expected) = contract.get(type_name) else {
            mismatches.push(format!("type {type_name} is not in the contract"));
            continue;
        };
        for (field, signature) in fields {
            match expected.get(field) {
                None => mismatches.push(format!("{type_name}.{field} is not in the contract")),
                Some(want) if want != signature => mismatches.push(format!(
                    "{type_name}.{field}: contract has {want}, Rust has {signature}"
                )),
                Some(_) => {}
            }
        }
    }

    for (type_name, fields) in &contract {
        let Some(have) = ours.get(type_name) else {
            mismatches.push(format!("type {type_name} from the contract is missing"));
            continue;
        };
        for field in fields.keys().filter(|f| !have.contains_key(*f)) {
            mismatches.push(format!("{type_name}.{field} from the contract is missing"));
        }
    }

    assert!(
        mismatches.is_empty(),
        "schema drift:\n{}",
        mismatches.join("\n")
    );
}
