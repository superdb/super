//! Rust types in SuperDB and back.
//!
//! This writes the shapes of the SuperDB book as values of the Rust types
//! `Shape` and `Dimensions` to a BSUP file, queries them with the `super`
//! command, and reads query results back into the same Rust types.
//!
//! ```text
//! cargo run -p superdb --example shapes            # finds super on your PATH
//! SUPER=~/repo/super/dist/super cargo run -p superdb --example shapes
//! ```

use std::process::Command;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Shape {
    id: i64,
    dimensions: Dimensions,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
enum Dimensions {
    Rectangle { width: i64, height: i64 },
    Circle { radius: i64 },
    Square { side: i64 },
    Vector(Vec<i64>),
}

/// The area of a shape.  The compiler checks that every kind is handled.
fn area(shape: &Shape) -> f64 {
    match &shape.dimensions {
        Dimensions::Rectangle { width, height } => (width * height) as f64,
        Dimensions::Circle { radius } => std::f64::consts::PI * (*radius as f64).powi(2),
        Dimensions::Square { side } => (side * side) as f64,
        Dimensions::Vector(_) => 0.0,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let shapes = vec![
        Shape {
            id: 1,
            dimensions: Dimensions::Rectangle {
                width: 2,
                height: 1,
            },
        },
        Shape {
            id: 2,
            dimensions: Dimensions::Circle { radius: 3 },
        },
        Shape {
            id: 3,
            dimensions: Dimensions::Square { side: 5 },
        },
        Shape {
            id: 4,
            dimensions: Dimensions::Circle { radius: 7 },
        },
        Shape {
            id: 5,
            dimensions: Dimensions::Vector(vec![1, 2, 3, 2, 1]),
        },
    ];

    println!("=== The super type of the Rust type Shape\n");
    println!(
        "{:?}\n",
        superdb::type_of::<Shape>(&superdb::Context::new())?
    );

    println!("=== The shapes as SUP\n");
    let mut f = superdb::sup::Formatter::new();
    for shape in &shapes {
        println!("{}", f.format(&superdb::to_value(shape)?));
    }

    let path = std::env::temp_dir().join("shapes.bsup");
    std::fs::write(&path, superdb::to_vec(&shapes)?)?;

    let sup = std::env::var("SUPER").unwrap_or_else(|_| "super".to_string());
    let run = |format: &str, query: &str| -> std::io::Result<Vec<u8>> {
        println!("\n$ super {format} -c '{query}' shapes.bsup");
        let out = Command::new(&sup)
            .args(format.split_whitespace())
            .args(["-c", query])
            .arg(&path)
            .output()?;
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
        Ok(out.stdout)
    };

    println!("\n=== Queries");
    for query in [
        "values typeof(this) | head 1",
        "aggregate count() by kind:=nameof(under(dimensions)) | sort kind",
        "values {id, radius: dimensions.(Dimensions_Circle)?.radius ?? 0}",
    ] {
        print!("{}", String::from_utf8_lossy(&run("-s", query)?));
    }

    println!("\n=== Query results back in Rust");
    let round: Vec<Shape> = superdb::from_slice(&run(
        "-f bsup",
        "where is(dimensions, <Dimensions_Circle>) | sort id",
    )?)?;
    for shape in &round {
        println!("shape {} has area {:.2}", shape.id, area(shape));
    }

    let all: Vec<Shape> = superdb::from_slice(&run("-f bsup", "sort id")?)?;
    assert_eq!(all, shapes);
    println!("\nall shapes came back from SuperDB identical to the Rust originals");
    Ok(())
}
