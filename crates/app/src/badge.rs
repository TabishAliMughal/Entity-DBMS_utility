//! A small mark per engine: two letters on a colour of our own. These are not the products'
//! logos, whose trademark terms do not clearly allow showing them here; the full name is in the
//! tooltip.

use dbms_core::Engine;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// Letters and background. Every background keeps white text readable.
fn mark(engine: Engine) -> (&'static str, u32) {
    use Engine::*;
    match engine {
        MySql => ("My", 0x1d_5f_8a),
        MariaDb => ("Ma", 0x7a_4a_2b),
        Percona => ("Pe", 0x9a_3b_12),
        TiDb => ("Ti", 0xa8_24_3c),
        AuroraMySql => ("Au", 0x1d_5f_8a),
        RdsMySql => ("Rm", 0x1d_5f_8a),
        PostgreSql => ("Pg", 0x35_4f_8f),
        CockroachDb => ("Cr", 0x4b_2e_83),
        YugabyteDb => ("Yb", 0x8a_2d_6b),
        AuroraPostgres => ("Au", 0x35_4f_8f),
        RdsPostgres => ("Rp", 0x35_4f_8f),
        Redshift => ("Rs", 0x6d_2f_5c),
        SqlServer => ("Ms", 0x8f_2d_2d),
        AzureSql => ("Az", 0x0b_5c_a8),
        Sqlite => ("Sl", 0x0f_6b_6b),
        LibSql => ("Ls", 0x14_66_3f),
        D1 => ("D1", 0x9c_4a_00),
        DuckDb => ("Dk", 0x6b_5a_00),
        Oracle => ("Or", 0xa1_1d_1d),
        ClickHouse => ("Ch", 0x5c_55_00),
        Snowflake => ("Sf", 0x0b_6e_8f),
        Odbc => ("Od", 0x4a_4a_55),
    }
}

/// `active` is dimmed when false; `contrast` uses the system's own colours.
pub fn badge(id: impl Into<ElementId>, engine: Engine, active: bool, contrast: bool, cx: &App) -> Stateful<Div> {
    let (letters, colour) = mark(engine);
    div()
        .id(id.into())
        .flex_none()
        .w(px(22.))
        .h(px(16.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(10.))
        .font_weight(FontWeight::BOLD)
        .map(|d| {
            if contrast {
                d.border_1().border_color(cx.theme().foreground).text_color(cx.theme().foreground)
            } else {
                d.bg(rgb(colour)).text_color(white())
            }
        })
        .when(!active, |d| d.opacity(0.45))
        .tooltip(move |window, cx| Tooltip::new(engine.name()).build(window, cx))
        .child(letters)
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use dbms_core::Engine;

    #[test]
    fn every_engine_has_two_letters() {
        for engine in Engine::ALL {
            assert_eq!(super::mark(engine).0.chars().count(), 2, "{}", engine.name());
        }
    }
}
