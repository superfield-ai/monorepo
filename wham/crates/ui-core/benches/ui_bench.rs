use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use ui_core::text::TextBuffer;
use ui_core::theme::Theme;
use ui_core::ui::{sort_order, SortDirection, SortKey, TableColumn, TableModel, TableState, Ui};

fn bench_build_form(c: &mut Criterion) {
    let mut group = c.benchmark_group("ui_build_form");
    for widget_count in [10, 50, 100] {
        group.bench_with_input(
            BenchmarkId::from_parameter(widget_count),
            &widget_count,
            |b, &n| {
                let theme = Theme::default_light();
                let mut buffers: Vec<TextBuffer> = (0..n)
                    .map(|i| TextBuffer::new(format!("value {}", i)))
                    .collect();
                b.iter(|| {
                    let mut ui = Ui::new(800.0, 600.0, theme.clone());
                    ui.begin_frame(Vec::new(), 800.0, 600.0, 1.0, 0.0);
                    for (i, buffer) in buffers.iter_mut().enumerate() {
                        match i % 4 {
                            0 => {
                                ui.label(&format!("Label {}", i));
                            }
                            1 => {
                                ui.button(&format!("Button {}", i));
                            }
                            2 => {
                                let mut checked = i % 2 == 0;
                                ui.checkbox(&format!("Check {}", i), &mut checked);
                            }
                            3 => {
                                ui.text_input(&format!("Input {}", i), buffer, "placeholder");
                            }
                            _ => unreachable!(),
                        }
                    }
                    ui.end_frame()
                });
            },
        );
    }
    group.finish();
}

fn bench_id_stack(c: &mut Criterion) {
    c.bench_function("ui_id_stack_push_pop_hash_1000", |b| {
        let theme = Theme::default_light();
        b.iter(|| {
            let mut ui = Ui::new(800.0, 600.0, theme.clone());
            ui.begin_frame(Vec::new(), 800.0, 600.0, 1.0, 0.0);
            for i in 0u64..1_000 {
                ui.push_id(i);
                ui.label(&format!("item {}", i));
                ui.pop_id();
            }
            ui.end_frame()
        });
    });
}

fn bench_hash_id_standalone(c: &mut Criterion) {
    c.bench_function("hash_id_depth_10", |b| {
        b.iter(|| {
            let mut hasher = DefaultHasher::new();
            // Simulate an ID stack of depth 10
            for i in 0u64..10 {
                i.hash(&mut hasher);
            }
            "widget_label".hash(&mut hasher);
            hasher.finish()
        });
    });
}

fn queue_table() -> TableModel {
    TableModel {
        columns: vec![
            TableColumn::new("group", "Priority group", true),
            TableColumn::new("age", "Age", true),
            TableColumn::new("transaction", "Transaction", true),
        ],
        rows: (0..1000usize)
            .map(|i| {
                vec![
                    format!("{}", 1 + (i * 7) % 4),
                    format!("{} days (overdue_age_days)", (i * 13) % 40),
                    format!("PO-{}-{}", 1000 + (i * 31) % 400, 1 + i % 3),
                ]
            })
            .collect(),
    }
}

fn bench_table_1000(c: &mut Criterion) {
    let model = queue_table();
    let keys = vec![
        SortKey::new("group", SortDirection::Ascending),
        SortKey::new("age", SortDirection::Descending),
        SortKey::new("transaction", SortDirection::Ascending),
    ];
    c.bench_function("table_sort_1000_rows_3_keys", |b| {
        b.iter(|| sort_order(&model, &keys));
    });
    c.bench_function("table_frame_1000_rows", |b| {
        let mut state = TableState::new();
        state.sort = keys.clone();
        state.reorder(&model);
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        b.iter(|| {
            ui.begin_frame(Vec::new(), 800.0, 600.0, 1.0, 0.0);
            ui.table("queue", &model, &mut state, 400.0);
            ui.end_frame()
        });
    });
}

criterion_group!(
    benches,
    bench_build_form,
    bench_id_stack,
    bench_hash_id_standalone,
    bench_table_1000
);
criterion_main!(benches);
