//! Query-level benchmarks driving the library directly. Run with
//! `cargo bench`; `cargo bench -- --test` runs every benchmark once.

use criterion::{Criterion, criterion_group, criterion_main};
use sheetql::database::{Database, Schema, Table};
use sheetql::engine::run_query;
use sheetql::loader::{CsvOptions, load_database_with_options};
use sheetql::value::Value;

const ROWS: usize = 100_000;

fn sales_table(rows: usize) -> Table {
    let cities = ["NY", "LA", "SF", "Chicago", "Boston"];
    let data = (0..rows)
        .map(|index| {
            vec![
                Value::Int(index as i64),
                Value::Text(format!("user_{index}")),
                Value::Text(cities[index % cities.len()].to_string()),
                Value::Float(index as f64 * 0.5),
                Value::Bool(index % 2 == 0),
            ]
        })
        .collect();
    Table {
        name: "sales".to_string(),
        columns: vec![
            "id".to_string(),
            "name".to_string(),
            "city".to_string(),
            "amount".to_string(),
            "flag".to_string(),
        ],
        rows: data,
    }
}

fn keyed_table(name: &str, rows: usize) -> Table {
    Table {
        name: name.to_string(),
        columns: vec!["id".to_string(), "label".to_string()],
        rows: (0..rows)
            .map(|index| {
                vec![
                    Value::Int(index as i64),
                    Value::Text(format!("label_{index}")),
                ]
            })
            .collect(),
    }
}

fn schema_with_tables(tables: Vec<Table>) -> Schema {
    let mut schema = Schema::new();
    let mut database = Database::named("bench");
    for table in tables {
        database.add_table(table);
    }
    schema.add_database(database);
    schema.set_current_database("bench").unwrap();
    schema
}

fn run(schema: &mut Schema, sql: &str) {
    run_query(schema, sql).expect("benchmark query succeeds");
}

fn bench_queries(c: &mut Criterion) {
    let mut schema = schema_with_tables(vec![sales_table(ROWS)]);
    let mut group = c.benchmark_group("queries");
    for (name, sql) in [
        ("scan", "SELECT * FROM sales"),
        ("filter", "SELECT * FROM sales WHERE amount > 5000"),
        ("like_prefix", "SELECT * FROM sales WHERE name LIKE 'user_1%'"),
        (
            "group_by",
            "SELECT city, COUNT(*), SUM(amount) FROM sales GROUP BY city",
        ),
        ("order_by", "SELECT * FROM sales ORDER BY name"),
        (
            "order_by_limit",
            "SELECT * FROM sales ORDER BY amount DESC LIMIT 10",
        ),
        ("distinct", "SELECT DISTINCT city FROM sales"),
    ] {
        group.bench_function(name, |b| b.iter(|| run(&mut schema, sql)));
    }
    group.finish();
}

fn bench_join(c: &mut Criterion) {
    let mut schema = schema_with_tables(vec![keyed_table("left_table", 10_000), keyed_table("right_table", 10_000)]);
    c.bench_function("join_10k_equi", |b| {
        b.iter(|| {
            run(
                &mut schema,
                "SELECT COUNT(*) FROM left_table JOIN right_table \
                 ON left_table.id = right_table.id",
            )
        })
    });
}

fn bench_load(c: &mut Criterion) {
    let path = std::env::temp_dir().join(format!("sheetql_bench_load_{}.csv", std::process::id()));
    let mut content = String::from("id,name,city,amount\n");
    for index in 0..50_000 {
        content.push_str(&format!("{index},user_{index},NY,{}\n", index as f64 * 0.5));
    }
    std::fs::write(&path, content).expect("write benchmark csv");
    let path = path.to_string_lossy().into_owned();
    let options = CsvOptions::default();
    c.bench_function("load_csv_50k", |b| {
        b.iter(|| load_database_with_options(&path, None, &options).expect("csv loads"))
    });
    std::fs::remove_file(&path).ok();
}

criterion_group!(benches, bench_queries, bench_join, bench_load);
criterion_main!(benches);
