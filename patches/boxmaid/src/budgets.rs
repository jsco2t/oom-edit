use crate::{render, Error, Options};

#[test]
fn rejects_overlong_input_before_parsing() {
    let source = format!("%% {}\nflowchart LR\nA --> B", "a".repeat(8_193));
    rejects(&source, "source size");
}

#[test]
fn rejects_packet_ranges_outside_budget() {
    let source = "packet-beta\n0-5000: \"oversized field\"";
    rejects(source, "packet bit count");
}

#[test]
fn rejects_gantt_durations_outside_budget() {
    let source = "gantt\nexcludes weekends\nA : 2026-01-01, 50000d";
    rejects(source, "Gantt duration");
}

#[test]
fn rejects_grouped_edges_outside_budget() {
    let group = |prefix| (0..15).map(|n| format!("{prefix}{n}")).collect::<Vec<_>>().join(" & ");
    let source = format!("flowchart LR\n{} --> {}", group('A'), group('B'));
    rejects(&source, "graph edge count");
}

#[test]
fn rejects_long_ranks_before_segment_expansion() {
    let source = format!("flowchart LR\nA {}> B", "-".repeat(100));
    rejects(&source, "graph rank count");
}

#[test]
fn renders_notebook_flowchart() {
    let source = include_str!("../tests/fixtures/infiniband.mmd");
    let picture = render(source, &Options { width: 80, ascii: false }).unwrap();
    let text = picture.to_string();
    assert!(picture.w <= 80);
    for label in ["Node A", "Node B", "InfiniBand switch fabric", "GPU and GPU memory"] {
        assert!(text.contains(label), "missing {label}");
    }
}

#[test]
fn renders_sequence_diagram() {
    let source = "sequenceDiagram\nparticipant A as Alice\nparticipant B as Bob\nA->>B: Ready?\nB-->>A: Ready";
    let picture = render(source, &Options { width: 80, ascii: false }).unwrap();
    let text = picture.to_string();
    assert!(picture.w <= 80);
    for label in ["Alice", "Bob", "Ready?"] {
        assert!(text.contains(label), "missing {label}");
    }
}

fn rejects(source: &str, resource: &'static str) {
    assert_eq!(render(source, &Options::default()), Err(Error::Budget(resource)));
}

#[test]
fn rejects_too_many_source_lines_and_unrepresentable_requested_width() {
    let source = format!("{}flowchart LR\nA --> B", "%%\n".repeat(255));
    rejects(&source, "source size");
    assert_eq!(render("flowchart LR\nA --> B", &Options { width: usize::MAX, ascii: false }), Err(Error::Budget("requested width")),);
}

#[test]
fn rejects_canvas_dimensions_and_area_before_allocation() {
    use crate::canvas::Canvas;

    for (width, height) in [(i64::MAX, 1), (1, i64::MAX), (257, 256)] {
        assert!(matches!(Canvas::new(width, height, false), Err(Error::Budget("canvas size"))));
    }
    assert!(Canvas::new(256, 256, false).is_ok());
}

#[test]
fn limits_graph_nodes_and_clusters() {
    use std::fmt::Write as _;

    let mut nodes = String::from("flowchart LR\n");
    for index in 0..129 {
        writeln!(nodes, "N{index}").unwrap();
    }
    rejects(&nodes, "graph node count");
    rejects(&format!("flowchart LR\n{}", "subgraph a\nA\nend\n".repeat(33)), "graph cluster count");
    rejects(&format!("flowchart LR\n{}A\n{}", "subgraph a\n".repeat(17), "end\n".repeat(17)), "graph cluster depth");
}

#[test]
fn limits_graph_segments_total_and_per_rank() {
    use std::fmt::Write as _;

    let mut source = String::from("flowchart LR\n");
    for index in 0..40 {
        writeln!(source, "N{index} --> N{}", index + 1).unwrap();
    }
    source.push_str(&"N0 --> N40\n".repeat(30));
    rejects(&source, "graph segment count");

    let concentrated = format!("flowchart LR\n{}", "A --> B\n".repeat(129));
    rejects(&concentrated, "graph segments per rank");
}

#[test]
fn rejects_out_of_range_packet_and_block_integers() {
    rejects("packet-beta\n0-9223372036854775807: \"larger than a packet\"", "packet bit count");
    rejects("packet-beta\n4095: \"last bit\"\n+2: \"beyond the end\"", "packet bit count");
    rejects("block-beta\nA:9223372036854775807", "block column count");
}

#[test]
fn renders_representative_input_for_all_families() {
    let sources = [
        "flowchart LR\nA --> B",
        "stateDiagram-v2\n[*] --> Idle",
        "C4Context\nPerson(user, \"User\")",
        "sequenceDiagram\nAlice->>Bob: Hello",
        "classDiagram\nclass Animal",
        "erDiagram\nA ||--o{ B : contains",
        "gantt\nA : 2026-01-01, 3d",
        "journey\nsection Main\nBuy : 5 : Customer",
        "timeline\n2026 : Started",
        "mindmap\n  root\n    child",
        "gitGraph\ncommit",
        "quadrantChart\nPoint: [0.2, 0.3]",
        "xychart-beta\nbar [1, 2]",
        "kanban\nTodo\n  task",
        "packet-beta\n0-7: \"octet\"",
        "sankey-beta\nA,B,3",
        "radar-beta\naxis a, b\ncurve c {1, 2}",
        "treemap-beta\nA: 10",
        "requirementDiagram\nrequirement Example {\n    id: 1\n}",
        "architecture-beta\nservice db(database)[Database]",
        "block-beta\ncolumns 2\nA B",
        "pie\n\"A\" : 2",
    ];
    for source in sources {
        let picture = render(source, &Options::default()).unwrap_or_else(|error| panic!("{source:?}: {error}"));
        assert!(picture.w > 0 && picture.h > 0, "{source:?}");
        assert!(picture.lines().iter().any(|line| !line.is_empty()), "{source:?}");
    }
}
