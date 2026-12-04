use oxml_layout::{
    Color, Diagnostic, FontManager, GlyphRun, GroupElement, Point, PositionedElement, Rect, Result,
    Transform, walk,
};
use rdocx_oxml::math::{
    BarPosition, FractionType, LimitLocation, MathAccent, MathArgument, MathBar, MathBorderBox,
    MathDelimiter, MathExpression, MathFraction, MathJustification, MathLimit, MathMatrix,
    MathNary, MathPreSubSuperscript, MathProperties, MathRadical, MathRun, MathScript, MathStyle,
    MathSubSuperscript, MatrixBaseJustification, OfficeMath,
};

const DEFAULT_MATH_FONT: &str = "Caladea";
const DEFAULT_MATH_SIZE: f64 = 11.0;
const SCRIPT_SCALE: f64 = 0.7;
const SUBSCRIPT_SHIFT_EM: f64 = 0.18;
const SUPERSCRIPT_SHIFT_EM: f64 = 0.43;
const GAP_EM: f64 = 0.12;
const RULE_EM: f64 = 0.055;
const MAX_DELIMITER_SCALE: f64 = 4.0;
const EQUATION_SPACING_EM: f64 = 0.107;
const LIMIT_GAP_EM: f64 = -0.29;
const MATH_TEXT_X_SCALE: f64 = 1.1;
const NARY_OPERATOR_X_SCALE: f64 = 1.89;
const NARY_UPPER_GAP_EM: f64 = 0.482;
const NARY_LOWER_GAP_EM: f64 = 0.3;
const DEFAULT_DISPLAY_PRE_SPACING: f64 = 8.36;

#[derive(Debug, Clone, Copy)]
struct MathLayoutStyle {
    font_size: f64,
    root_size: f64,
    display: bool,
    cramped: bool,
    script_level: u8,
}

impl MathLayoutStyle {
    fn new(font_size: f64, display: bool) -> Self {
        Self {
            font_size,
            root_size: font_size,
            display,
            cramped: false,
            script_level: 0,
        }
    }

    fn argument(self) -> Self {
        Self {
            display: false,
            ..self
        }
    }
    fn cramped(self) -> Self {
        Self {
            display: false,
            cramped: true,
            ..self
        }
    }
    fn with_size(self, font_size: f64) -> Self {
        Self {
            font_size,
            display: false,
            ..self
        }
    }
    fn script(self, scale: f64) -> Self {
        Self {
            font_size: self.font_size * scale,
            display: false,
            script_level: self.script_level.saturating_add(1).min(2),
            ..self
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MeasuredMath {
    pub(crate) width: f64,
    pub(crate) ascent: f64,
    pub(crate) descent: f64,
    pub(crate) group: GroupElement,
    // Font-requested white space above ink, retained when a box owns the row top.
    top_padding: f64,
    // The completed terminal atom has this correction in width already. Script
    // attachment consumes that advance before applying its own positioning rule.
    terminal_italic_advance: f64,
}

impl MeasuredMath {
    pub(crate) fn height(&self) -> f64 {
        self.ascent + self.descent
    }

    fn for_script_attachment(mut self) -> Self {
        self.width -= self.terminal_italic_advance;
        self.terminal_italic_advance = 0.0;
        self
    }

    fn empty() -> Self {
        Self {
            width: 0.0,
            ascent: 0.0,
            descent: 0.0,
            group: group(Vec::new()),
            terminal_italic_advance: 0.0,
            top_padding: 0.0,
        }
    }

    #[cfg(test)]
    fn is_bounded(&self) -> bool {
        self.width.is_finite()
            && self.ascent.is_finite()
            && self.descent.is_finite()
            && self.width >= 0.0
            && self.ascent >= 0.0
            && self.descent >= 0.0
    }
}

pub(crate) fn layout_officemath(
    equation: &OfficeMath,
    fm: &mut FontManager,
    font_size: f64,
    color: Color,
    available_width: f64,
    math_properties: Option<&MathProperties>,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(MeasuredMath, bool)> {
    let size = equation_explicit_font_size(equation)
        .and_then(finite_positive)
        .or_else(|| finite_positive(font_size))
        .unwrap_or(DEFAULT_MATH_SIZE);
    let font_family = math_properties
        .and_then(|properties| properties.math_font.as_deref())
        .filter(|family| !family.is_empty())
        .or(Some(DEFAULT_MATH_FONT));
    let mut equation = equation.clone();
    apply_limit_defaults(&mut equation, math_properties);
    if equation.has_unsupported_content() {
        diagnostics.push(Diagnostic {
            message: format!(
                "OfficeMath content at {source_path} was preserved but could not be rendered"
            ),
        });
    }

    match &equation {
        OfficeMath::Inline(value) => Ok((
            layout_expressions(
                &value.expressions,
                fm,
                font_family,
                MathLayoutStyle::new(size, false),
                color,
                size * EQUATION_SPACING_EM,
                source_path,
                diagnostics,
            )?,
            false,
        )),
        OfficeMath::Display(value) => {
            let mut equations = Vec::with_capacity(value.equations.len());
            for (index, equation) in value.equations.iter().enumerate() {
                equations.push(layout_expressions(
                    &equation.expressions,
                    fm,
                    font_family,
                    MathLayoutStyle::new(size, true),
                    color,
                    size * EQUATION_SPACING_EM,
                    &format!("{source_path}/equation/{index}"),
                    diagnostics,
                )?);
            }
            let inter_spacing = math_properties
                .and_then(|properties| properties.inter_spacing)
                .map_or(0.0, twips_to_points);
            let mut measured = layout_spaced_sequence(equations, inter_spacing);
            let font_id = fm.resolve_font_for_text(font_family, false, false, "x")?;
            let data = fm.font_data(font_id)?;
            if let Some(leading) = ttf_parser::Face::parse(&data.data, data.face_index)
                .ok()
                .and_then(|face| {
                    Some(
                        f64::from(face.tables().math?.constants?.math_leading().value) * size
                            / f64::from(face.units_per_em()),
                    )
                })
            {
                // A display frame starts above its ink by MathLeading. Face
                // ascenders include blank space and differ across constructs.
                let shift = leading.max(0.0) + measured.top_padding - ink_bounds(&measured, fm).y;
                let run_only = value.equations.iter().all(|equation| {
                    equation
                        .expressions
                        .iter()
                        .all(|expression| matches!(expression, MathExpression::Run(_)))
                });
                let lower = if run_only { 0.0 } else { -measured.ascent };
                let shift = shift.clamp(lower, size * MAX_DELIMITER_SCALE);
                measured.group.transform.f += shift;
                measured.ascent += shift;
            }
            let left_margin = math_properties
                .and_then(|properties| properties.left_margin)
                .map_or(0.0, twips_to_points);
            let right_margin = math_properties
                .and_then(|properties| properties.right_margin)
                .map_or(0.0, twips_to_points);
            let intra_spacing = math_properties
                .and_then(|properties| properties.intra_spacing)
                .map_or(0.0, twips_to_points);
            let pre_spacing = math_properties
                .and_then(|properties| properties.pre_spacing)
                .map_or(DEFAULT_DISPLAY_PRE_SPACING, twips_to_points);
            let post_spacing = math_properties
                .and_then(|properties| properties.post_spacing)
                .map_or(0.0, twips_to_points);
            let content_width = (available_width - left_margin - right_margin).max(0.0);
            let x = match value
                .properties
                .justification
                .or_else(|| math_properties.and_then(|properties| properties.justification))
                .unwrap_or(MathJustification::CenterGroup)
            {
                MathJustification::Left => left_margin + intra_spacing,
                MathJustification::Right => {
                    left_margin + (content_width - measured.width - intra_spacing).max(0.0)
                }
                MathJustification::Center | MathJustification::CenterGroup => {
                    left_margin + ((content_width - measured.width) / 2.0).max(0.0)
                }
            };
            let width = available_width.max(measured.width);
            Ok((
                MeasuredMath {
                    terminal_italic_advance: 0.0,
                    top_padding: 0.0,
                    width,
                    ascent: measured.ascent + pre_spacing,
                    descent: measured.descent + post_spacing,
                    group: group(vec![translated(measured.group, x, pre_spacing)]),
                },
                true,
            ))
        }
    }
}

fn ink_bounds(value: &MeasuredMath, fm: &FontManager) -> Rect {
    fn include(bounds: &mut Option<Rect>, rect: Rect) {
        *bounds = Some(match *bounds {
            None => rect,
            Some(old) => {
                let x = old.x.min(rect.x);
                let y = old.y.min(rect.y);
                Rect {
                    x,
                    y,
                    width: (old.x + old.width).max(rect.x + rect.width) - x,
                    height: (old.y + old.height).max(rect.y + rect.height) - y,
                }
            }
        });
    }
    let mut bounds = None;
    let mut complete = true;
    walk(&value.group.children, &mut |element, transform| {
        let transform = transform.then(value.group.transform);
        match element {
            PositionedElement::Text(run) => {
                let Ok(data) = fm.font_data(run.font_id) else {
                    complete = false;
                    return;
                };
                let Ok(mut face) = ttf_parser::Face::parse(&data.data, data.face_index) else {
                    complete = false;
                    return;
                };
                for (tag, coordinate) in &data.variations {
                    if face
                        .set_variation(ttf_parser::Tag::from_bytes(tag), *coordinate)
                        .is_none()
                    {
                        complete = false;
                        return;
                    }
                }
                let scale = run.font_size / f64::from(face.units_per_em());
                let mut pen = run.origin.x;
                for (index, glyph) in run.glyph_ids.iter().enumerate() {
                    if let Some(ink) = face.glyph_bounding_box(ttf_parser::GlyphId(*glyph)) {
                        let mut rect = Rect {
                            x: pen + f64::from(ink.x_min) * scale,
                            y: run.origin.y - f64::from(ink.y_max) * scale,
                            width: (f64::from(ink.x_max) - f64::from(ink.x_min)) * scale,
                            height: (f64::from(ink.y_max) - f64::from(ink.y_min)) * scale,
                        };
                        if data.synthetic_italic {
                            let top = (run.origin.y - rect.y) * 12.0_f64.to_radians().tan();
                            let bottom =
                                (run.origin.y - rect.y - rect.height) * 12.0_f64.to_radians().tan();
                            rect.x += top.min(bottom);
                            rect.width += (top - bottom).abs();
                        }
                        if data.synthetic_bold {
                            let half_stroke = run.font_size / 48.0;
                            rect.x -= half_stroke;
                            rect.y -= half_stroke;
                            rect.width += 2.0 * half_stroke;
                            rect.height += 2.0 * half_stroke;
                        }
                        include(&mut bounds, transform.transform_rect_bbox(rect));
                    }
                    pen += run.advances.get(index).copied().unwrap_or(0.0);
                }
            }
            PositionedElement::Line {
                start, end, width, ..
            } => {
                let half = width / 2.0;
                include(
                    &mut bounds,
                    transform.transform_rect_bbox(Rect {
                        x: start.x.min(end.x) - half,
                        y: start.y.min(end.y) - half,
                        width: (start.x - end.x).abs() + width,
                        height: (start.y - end.y).abs() + width,
                    }),
                );
            }
            _ => {}
        }
    });
    if complete {
        bounds.unwrap_or(Rect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        })
    } else {
        Rect {
            x: 0.0,
            y: 0.0,
            width: value.width,
            height: value.height(),
        }
    }
}

fn math_script_context(
    fm: &mut FontManager,
    family: Option<&str>,
    context: MathLayoutStyle,
    levels: u8,
) -> Result<MathLayoutStyle> {
    let font_id = fm.resolve_font_for_text(family, false, false, "x")?;
    let data = fm.font_data(font_id)?;
    let level = context.script_level.saturating_add(levels).min(2);
    let ratio = ttf_parser::Face::parse(&data.data, data.face_index)
        .ok()
        .and_then(|face| face.tables().math)
        .and_then(|math| math.constants)
        .map(|c| {
            f64::from(if level == 1 {
                c.script_percent_scale_down()
            } else {
                c.script_script_percent_scale_down()
            }) / 100.0
        })
        .filter(|ratio| *ratio > 0.0 && *ratio <= 1.0);
    if let Some(ratio) = ratio {
        Ok(MathLayoutStyle {
            font_size: context.root_size * ratio,
            display: false,
            script_level: level,
            ..context
        })
    } else {
        // Fonts without MATH keep the historical recursive fallback size.
        Ok((0..levels).fold(context, |style, _| style.script(SCRIPT_SCALE)))
    }
}

fn space_after_script(fm: &mut FontManager, family: Option<&str>, size: f64) -> Result<f64> {
    let font_id = fm.resolve_font_for_text(family, false, false, "x")?;
    let data = fm.font_data(font_id)?;
    Ok(ttf_parser::Face::parse(&data.data, data.face_index)
        .ok()
        .and_then(|face| {
            let value = face.tables().math?.constants?.space_after_script().value;
            Some((f64::from(value) * size / f64::from(face.units_per_em())).clamp(0.0, size))
        })
        .unwrap_or(0.0))
}

fn script_shifts(
    base: &MeasuredMath,
    subscript: &MeasuredMath,
    superscript: &MeasuredMath,
    fm: &mut FontManager,
    family: Option<&str>,
    context: MathLayoutStyle,
) -> Result<(f64, f64)> {
    let font_size = context.font_size;
    let font_id = fm.resolve_font_for_text(family, false, false, "x")?;
    let data = fm.font_data(font_id)?;
    let face = ttf_parser::Face::parse(&data.data, data.face_index).ok();
    let Some((face, c)) = face
        .as_ref()
        .and_then(|face| Some((face, face.tables().math?.constants?)))
    else {
        let up = font_size * SUPERSCRIPT_SHIFT_EM;
        let mut down = font_size * SUBSCRIPT_SHIFT_EM;
        if subscript.height().max(superscript.height()) > font_size * SCRIPT_SCALE * 1.2 {
            down = down.max(subscript.ascent + superscript.descent + font_size * GAP_EM - up);
        }
        return Ok((down, up));
    };
    let em = font_size / f64::from(face.units_per_em());
    let base_ink = ink_bounds(base, fm);
    let sub_ink = ink_bounds(subscript, fm);
    let sup_ink = ink_bounds(superscript, fm);
    let simple = single_math_run(base)
        .filter(|run| run.glyph_ids.len() == 1)
        .is_some_and(|run| {
            !face
                .tables()
                .math
                .and_then(|m| m.glyph_info)
                .and_then(|i| i.extended_shapes)
                .is_some_and(|coverage| {
                    coverage
                        .get(ttf_parser::GlyphId(run.glyph_ids[0]))
                        .is_some()
                })
        });
    let initial_down = if simple {
        f64::from(c.subscript_shift_down().value) * em
    } else {
        base_ink.y + base_ink.height - base.ascent
            + f64::from(c.subscript_baseline_drop_min().value) * em
    };
    let initial_up = if simple {
        f64::from(if context.cramped {
            c.superscript_shift_up_cramped().value
        } else {
            c.superscript_shift_up().value
        }) * em
    } else {
        base.ascent - base_ink.y - f64::from(c.superscript_baseline_drop_max().value) * em
    };
    let mut down = initial_down
        .max(subscript.ascent - sub_ink.y - f64::from(c.subscript_top_max().value) * em);
    let up = initial_up.max(
        sup_ink.y + sup_ink.height - superscript.ascent
            + f64::from(c.superscript_bottom_min().value) * em,
    );
    if subscript.width > 0.0 && superscript.width > 0.0 {
        let actual_gap = down + sub_ink.y
            - subscript.ascent
            - (-up + sup_ink.y + sup_ink.height - superscript.ascent);
        down += (f64::from(c.sub_superscript_gap_min().value) * em - actual_gap).max(0.0);
    }
    Ok((down.max(0.0), up.max(0.0)))
}

fn apply_script_alternates(face: &ttf_parser::Face<'_>, level: u8, glyphs: &mut [u16]) {
    if level == 0 {
        return;
    }
    let Some(gsub) = face.tables().gsub else {
        return;
    };
    let Some(feature) = gsub.features.find(ttf_parser::Tag::from_bytes(b"ssty")) else {
        return;
    };
    for lookup_index in feature.lookup_indices {
        let Some(lookup) = gsub.lookups.get(lookup_index) else {
            continue;
        };
        for glyph in glyphs.iter_mut() {
            for subtable in lookup
                .subtables
                .into_iter::<ttf_parser::gsub::SubstitutionSubtable<'_>>()
            {
                let id = ttf_parser::GlyphId(*glyph);
                let replacement = match subtable {
                    ttf_parser::gsub::SubstitutionSubtable::Single(
                        ttf_parser::gsub::SingleSubstitution::Format1 { coverage, delta },
                    ) => coverage
                        .get(id)
                        .map(|_| ttf_parser::GlyphId(glyph.wrapping_add_signed(delta))),
                    ttf_parser::gsub::SubstitutionSubtable::Single(
                        ttf_parser::gsub::SingleSubstitution::Format2 {
                            coverage,
                            substitutes,
                        },
                    ) => coverage.get(id).and_then(|i| substitutes.get(i)),
                    ttf_parser::gsub::SubstitutionSubtable::Alternate(table) => table
                        .coverage
                        .get(id)
                        .and_then(|i| table.alternate_sets.get(i))
                        .and_then(|set| {
                            set.alternates
                                .get(u16::from(level - 1))
                                .or_else(|| set.alternates.get(0))
                        }),
                    _ => None,
                };
                if let Some(replacement) = replacement.filter(|id| id.0 < face.number_of_glyphs()) {
                    *glyph = replacement.0;
                    break;
                }
            }
        }
    }
}

fn single_math_run(value: &MeasuredMath) -> Option<&GlyphRun> {
    let mut children = value.group.children.as_slice();
    loop {
        match children {
            [PositionedElement::Text(run)] => return Some(run),
            [PositionedElement::Group(group)] => children = &group.children,
            _ => return None,
        }
    }
}

fn italic_correction(value: &MeasuredMath, fm: &FontManager) -> Option<f64> {
    let run = single_math_run(value)?;
    let data = fm.font_data(run.font_id).ok()?;
    let face = ttf_parser::Face::parse(&data.data, data.face_index).ok()?;
    let math = face.tables().math?;
    let glyph = ttf_parser::GlyphId(*run.glyph_ids.last()?);
    let correction = math
        .glyph_info
        .and_then(|info| info.italic_corrections)
        .and_then(|corrections| corrections.get(glyph))
        .map_or(0, |value| value.value);
    Some(
        (f64::from(correction) * run.font_size / f64::from(face.units_per_em()))
            .clamp(0.0, run.font_size * MAX_DELIMITER_SCALE),
    )
}

#[allow(clippy::too_many_arguments)]
fn layout_math_variant(
    text: &str,
    fm: &mut FontManager,
    family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    target_height: Option<f64>,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Option<MeasuredMath>> {
    let font_size = context.font_size;
    let font_id = fm.resolve_font_for_text(family, false, false, text)?;
    let data = fm.font_data(font_id)?;
    let Ok(face) = ttf_parser::Face::parse(&data.data, data.face_index) else {
        return Ok(None);
    };
    let Some(math) = face.tables().math else {
        return Ok(None);
    };
    let Some(glyph) = text
        .chars()
        .next()
        .and_then(|character| face.glyph_index(character))
    else {
        return Ok(None);
    };
    let Some(construction) = math
        .variants
        .and_then(|variants| variants.vertical_constructions.get(glyph))
    else {
        return Ok(None);
    };
    let em = font_size / f64::from(face.units_per_em());
    let target = target_height
        .unwrap_or_else(|| {
            math.constants.map_or(font_size, |c| {
                f64::from(
                    c.delimited_sub_formula_min_height()
                        .max(c.display_operator_min_height()),
                ) * em
            })
        })
        .clamp(0.0, font_size * MAX_DELIMITER_SCALE);
    let mut selected = None;
    for variant in construction.variants {
        selected = Some(variant.variant_glyph);
        if f64::from(variant.advance_measurement) * em >= target {
            break;
        }
    }
    let Some(glyph) = selected else {
        return Ok(None);
    };
    let Some(ink) = face.glyph_bounding_box(glyph) else {
        return Ok(None);
    };
    let mut measured = layout_text(
        text,
        fm,
        family,
        context,
        color,
        false,
        false,
        source_path,
        diagnostics,
    )?;
    let width = f64::from(face.glyph_hor_advance(glyph).unwrap_or(0)) * em;
    measured.width = width;
    measured.ascent = measured.ascent.max(f64::from(ink.y_max) * em);
    measured.descent = measured.descent.max(-f64::from(ink.y_min) * em);
    if let Some(PositionedElement::Text(run)) = measured.group.children.first_mut() {
        run.glyph_ids = vec![glyph.0];
        run.advances = vec![width];
        run.origin.y = measured.ascent;
    }
    Ok(Some(measured))
}

fn twips_to_points(value: u32) -> f64 {
    value as f64 / 20.0
}

fn equation_explicit_font_size(equation: &OfficeMath) -> Option<f64> {
    match equation {
        OfficeMath::Inline(value) => expressions_explicit_font_size(&value.expressions),
        OfficeMath::Display(display) => display
            .equations
            .iter()
            .find_map(|eq| expressions_explicit_font_size(&eq.expressions)),
    }
}

fn expressions_explicit_font_size(expressions: &[MathExpression]) -> Option<f64> {
    for expression in expressions {
        match expression {
            MathExpression::Run(run) => {
                if let Some(sz) = run.r_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
            }
            MathExpression::Fraction(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.numerator.expressions)
                    .or_else(|| expressions_explicit_font_size(&value.denominator.expressions))
                {
                    return Some(sz);
                }
            }
            MathExpression::Subscript(value) | MathExpression::Superscript(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.base.expressions)
                    .or_else(|| expressions_explicit_font_size(&value.script.expressions))
                {
                    return Some(sz);
                }
            }
            MathExpression::SubSuperscript(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.base.expressions)
                    .or_else(|| expressions_explicit_font_size(&value.subscript.expressions))
                    .or_else(|| expressions_explicit_font_size(&value.superscript.expressions))
                {
                    return Some(sz);
                }
            }
            MathExpression::PreSubSuperscript(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.base.expressions)
                    .or_else(|| expressions_explicit_font_size(&value.subscript.expressions))
                    .or_else(|| expressions_explicit_font_size(&value.superscript.expressions))
                {
                    return Some(sz);
                }
            }
            MathExpression::Radical(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.base.expressions)
                    .or_else(|| expressions_explicit_font_size(&value.degree.expressions))
                {
                    return Some(sz);
                }
            }
            MathExpression::Matrix(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                for row in &value.rows {
                    for cell in &row.cells {
                        if let Some(sz) = expressions_explicit_font_size(&cell.expressions) {
                            return Some(sz);
                        }
                    }
                }
            }
            MathExpression::LowerLimit(value) | MathExpression::UpperLimit(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.base.expressions)
                    .or_else(|| expressions_explicit_font_size(&value.limit.expressions))
                {
                    return Some(sz);
                }
            }
            MathExpression::Nary(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.base.expressions)
                    .or_else(|| expressions_explicit_font_size(&value.subscript.expressions))
                    .or_else(|| expressions_explicit_font_size(&value.superscript.expressions))
                {
                    return Some(sz);
                }
            }
            MathExpression::Delimiter(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                for arg in &value.arguments {
                    if let Some(sz) = expressions_explicit_font_size(&arg.expressions) {
                        return Some(sz);
                    }
                }
            }
            MathExpression::Accent(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.base.expressions) {
                    return Some(sz);
                }
            }
            MathExpression::Bar(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.base.expressions) {
                    return Some(sz);
                }
            }
            MathExpression::BorderBox(value) => {
                if let Some(sz) = value.ctrl_pr.as_ref().and_then(|rpr| rpr.sz) {
                    return Some(sz.to_pt());
                }
                if let Some(sz) = expressions_explicit_font_size(&value.base.expressions) {
                    return Some(sz);
                }
            }
        }
    }
    None
}

fn apply_limit_defaults(equation: &mut OfficeMath, properties: Option<&MathProperties>) {
    let Some(properties) = properties else {
        return;
    };
    let equations = match equation {
        OfficeMath::Inline(equation) => std::slice::from_mut(equation),
        OfficeMath::Display(display) => display.equations.as_mut_slice(),
    };
    for equation in equations {
        apply_expression_limit_defaults(&mut equation.expressions, properties);
    }
}

fn apply_expression_limit_defaults(
    expressions: &mut [MathExpression],
    properties: &MathProperties,
) {
    fn argument(argument: &mut MathArgument, properties: &MathProperties) {
        apply_expression_limit_defaults(&mut argument.expressions, properties);
    }

    for expression in expressions {
        match expression {
            MathExpression::Run(_) => {}
            MathExpression::Fraction(value) => {
                argument(&mut value.numerator, properties);
                argument(&mut value.denominator, properties);
            }
            MathExpression::Subscript(value) | MathExpression::Superscript(value) => {
                argument(&mut value.base, properties);
                argument(&mut value.script, properties);
            }
            MathExpression::SubSuperscript(value) => {
                argument(&mut value.base, properties);
                argument(&mut value.subscript, properties);
                argument(&mut value.superscript, properties);
            }
            MathExpression::PreSubSuperscript(value) => {
                argument(&mut value.base, properties);
                argument(&mut value.subscript, properties);
                argument(&mut value.superscript, properties);
            }
            MathExpression::Radical(value) => {
                argument(&mut value.degree, properties);
                argument(&mut value.base, properties);
            }
            MathExpression::Matrix(value) => {
                for row in &mut value.rows {
                    for cell in &mut row.cells {
                        argument(cell, properties);
                    }
                }
            }
            MathExpression::LowerLimit(value) | MathExpression::UpperLimit(value) => {
                argument(&mut value.base, properties);
                argument(&mut value.limit, properties);
            }
            MathExpression::Nary(value) => {
                if value.limit_location.is_none() {
                    let is_integral = value.character.is_empty()
                        || value.character.chars().any(|character| {
                            matches!(character, '\u{222b}' | '\u{222c}' | '\u{222d}' | '\u{222e}')
                        });
                    value.limit_location = if is_integral {
                        properties.integral_limit_location
                    } else {
                        properties.nary_limit_location
                    };
                }
                argument(&mut value.base, properties);
                argument(&mut value.subscript, properties);
                argument(&mut value.superscript, properties);
            }
            MathExpression::Delimiter(value) => {
                for argument_value in &mut value.arguments {
                    argument(argument_value, properties);
                }
            }
            MathExpression::Accent(value) => argument(&mut value.base, properties),
            MathExpression::Bar(value) => argument(&mut value.base, properties),
            MathExpression::BorderBox(value) => argument(&mut value.base, properties),
        }
    }
}

/// One atom (or class-transparent glue) of a formula list, before layout.
struct ListItem<'a> {
    /// Expression the item came from; runs contribute several items.
    expression: usize,
    body: ListBody<'a>,
    /// Class seen by the previous and by the following atom. `None` is glue
    /// (spaces), which neither takes nor changes inter-atom spacing.
    classes: Option<(MathAtom, MathAtom)>,
}

// Short-lived per-list items. Boxing the run would add an allocation per atom.
#[allow(clippy::large_enum_variant)]
enum ListBody<'a> {
    /// Part of a run: one non-ordinary atom, a stretch of ordinary
    /// characters, or explicit spacing.
    Text(MathRun),
    Structure(&'a MathExpression),
}

fn layout_expressions(
    expressions: &[MathExpression],
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    spacing: f64,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let font_id = fm.resolve_font_for_text(font_family, false, false, "x")?;
    let data = fm.font_data(font_id)?;
    let has_math = ttf_parser::Face::parse(&data.data, data.face_index)
        .ok()
        .is_some_and(|face| face.tables().math.is_some());
    // Faces without a MATH table get a small calibrated gap between adjacent
    // top-level structures, matching Word's layout of the same equation.
    let structure_gap = if has_math { 0.0 } else { spacing.max(0.0) };

    let mut items = Vec::new();
    for (index, expression) in expressions.iter().enumerate() {
        match expression {
            MathExpression::Run(run) => {
                for (text, class) in run_atoms(run) {
                    let mut part = run.clone();
                    part.text = text;
                    items.push(ListItem {
                        expression: index,
                        body: ListBody::Text(part),
                        classes: class.map(|class| (class, class)),
                    });
                }
            }
            _ => items.push(ListItem {
                expression: index,
                body: ListBody::Structure(expression),
                classes: Some(structure_classes(expression)),
            }),
        }
    }
    resolve_binary_atoms(&mut items);

    let script = context.script_level > 0;
    let mut pieces = Vec::with_capacity(items.len() * 2);
    let mut previous: Option<(usize, MathAtom, bool)> = None;
    for item in &items {
        let path = format!("{source_path}/expression/{}", item.expression);
        let structure = matches!(item.body, ListBody::Structure(_));
        if let Some((left, _)) = item.classes
            && let Some((expression, class, previous_structure)) = previous
        {
            let atom_space = font_size * f64::from(inter_atom_space_mu(class, left, script)) / 18.0;
            let gap = if expression == item.expression {
                atom_space
            } else if structure && previous_structure && structure_gap > 0.0 {
                structure_gap
            } else if structure || previous_structure {
                atom_space + structure_gap
            } else {
                atom_space
            };
            if gap > 0.0 {
                pieces.push(MathAtom::spacer(gap));
            }
        }
        pieces.push(match &item.body {
            ListBody::Text(part) if has_math => {
                layout_run(part, fm, font_family, context, color, &path, diagnostics)?
            }
            ListBody::Text(part) => {
                layout_fallback_run(part, fm, font_family, context, color, &path, diagnostics)?
            }
            ListBody::Structure(expression) => layout_expression(
                expression,
                fm,
                font_family,
                context,
                color,
                &path,
                diagnostics,
            )?,
        });
        if let Some((_, right)) = item.classes {
            previous = Some((item.expression, right, structure));
        }
    }
    if pieces.len() == 1 {
        return Ok(pieces.pop().expect("one piece"));
    }
    Ok(layout_sequence(pieces))
}

/// Split a run into TeX atoms. Ordinary characters stay together; every
/// other atom is its own part. Spaces are glue (`None`).
fn run_atoms(run: &MathRun) -> Vec<(String, Option<MathAtom>)> {
    if run.text.chars().all(is_math_glue) {
        return vec![(run.text.clone(), None)];
    }
    // `m:lit` and normal text (`\text{…}`) are single ordinary atoms; an
    // upright normal-text name (`\sin`, `\operatorname{tr}`, `lim`) is an
    // operator.
    if run.properties.literal == Some(true) {
        return vec![(run.text.clone(), Some(MathAtom::Ordinary))];
    }
    if run.properties.normal == Some(true) {
        let function = run.properties.style.is_none()
            && run.text.chars().count() > 1
            && run.text.chars().all(char::is_alphabetic);
        let class = if function {
            MathAtom::Operator
        } else {
            MathAtom::Ordinary
        };
        return vec![(run.text.clone(), Some(class))];
    }
    let chars: Vec<char> = run.text.chars().collect();
    let mut atoms: Vec<(String, Option<MathAtom>)> = Vec::new();
    for (index, &ch) in chars.iter().enumerate() {
        let class = if is_math_glue(ch) {
            None
        } else {
            Some(MathAtom::classify_at(&chars, index))
        };
        match atoms.last_mut() {
            Some((text, last))
                if *last == class && matches!(class, None | Some(MathAtom::Ordinary)) =>
            {
                text.push(ch)
            }
            _ => atoms.push((ch.to_string(), class)),
        }
    }
    atoms
}

/// Spaces in a formula: explicit glue, never an atom.
fn is_math_glue(ch: char) -> bool {
    ch.is_whitespace() || typographic_space_em(ch).is_some()
}

/// Classes a structure presents to its left and right neighbours.
fn structure_classes(expression: &MathExpression) -> (MathAtom, MathAtom) {
    // A scripted or limited single atom keeps its class (`\lim_{x}` and
    // `\sum` are operators, `\overset{!}{=}` is a relation).
    let base_class = |base: &MathArgument| match base.expressions.as_slice() {
        [MathExpression::Run(run)] => match run_atoms(run).as_slice() {
            [(_, Some(class))] => *class,
            _ => MathAtom::Ordinary,
        },
        [MathExpression::Nary(_)] => MathAtom::Operator,
        _ => MathAtom::Ordinary,
    };
    let class = match expression {
        MathExpression::Nary(_) => MathAtom::Operator,
        MathExpression::Subscript(value) | MathExpression::Superscript(value) => {
            base_class(&value.base)
        }
        MathExpression::SubSuperscript(value) => base_class(&value.base),
        MathExpression::LowerLimit(value) | MathExpression::UpperLimit(value) => {
            base_class(&value.base)
        }
        // `m:d` is how Word stores plain brackets (`f(x)`, `2(x+1)`); it
        // spaces like an opening and a closing delimiter around its content.
        MathExpression::Delimiter(_) => return (MathAtom::Open, MathAtom::Close),
        _ => MathAtom::Ordinary,
    };
    (class, class)
}

/// TeXbook Appendix G rules 5 and 6: a binary operator needs an operand on
/// both sides. One that starts the list or follows Bin, Op, Rel, Open or
/// Punct, or that precedes Rel, Close or Punct or ends the list, is ordinary
/// (`-3`, `(-3`, `= -3`, `; -3`, `x^{-1}`).
fn resolve_binary_atoms(items: &mut [ListItem<'_>]) {
    fn ordinary(class: MathAtom) -> MathAtom {
        if class == MathAtom::Binary {
            MathAtom::Ordinary
        } else {
            class
        }
    }
    let mut previous: Option<usize> = None;
    for index in 0..items.len() {
        let Some((left, right)) = items[index].classes else {
            continue;
        };
        let before = previous
            .and_then(|p| items[p].classes)
            .map(|(_, right)| right);
        if left == MathAtom::Binary
            && before.is_none_or(|class| {
                matches!(
                    class,
                    MathAtom::Binary
                        | MathAtom::Operator
                        | MathAtom::Relation
                        | MathAtom::Open
                        | MathAtom::Punctuation
                )
            })
        {
            items[index].classes = Some((MathAtom::Ordinary, ordinary(right)));
        } else if matches!(
            left,
            MathAtom::Relation | MathAtom::Close | MathAtom::Punctuation
        ) && before == Some(MathAtom::Binary)
            && let Some(p) = previous
            && let Some((previous_left, _)) = items[p].classes
        {
            items[p].classes = Some((ordinary(previous_left), MathAtom::Ordinary));
        }
        previous = Some(index);
    }
    if let Some(p) = previous
        && let Some((left, MathAtom::Binary)) = items[p].classes
    {
        items[p].classes = Some((ordinary(left), MathAtom::Ordinary));
    }
}

/// Inter-atom space in mu (1/18 em) between a `left` and a `right` atom
/// (TeXbook chapter 18; `math_spacing` in tex.web). Rows and columns are
/// Ord, Op, Bin, Rel, Open, Close, Punct; the Inner row and column are not
/// needed because no OfficeMath structure is an inner atom. `1`, `3` and `4`
/// are thin, medium and thick spaces that vanish in script styles; `2` is a
/// thin space kept in every style; `*` cannot occur after rules 5 and 6.
fn inter_atom_space_mu(left: MathAtom, right: MathAtom, script: bool) -> u8 {
    const TABLE: [&[u8; 7]; 7] = [
        b"0234000", b"22*4000", b"33**3**", b"44*0400", b"00*0000", b"0234000", b"11*1111",
    ];
    match TABLE[left as usize][right as usize] {
        b'1' if !script => 3,
        b'2' => 3,
        b'3' if !script => 4,
        b'4' if !script => 5,
        _ => 0,
    }
}

fn layout_argument(
    argument: &MathArgument,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    layout_expressions(
        &argument.expressions,
        fm,
        font_family,
        context.argument(),
        color,
        0.0,
        source_path,
        diagnostics,
    )
}

fn layout_expression(
    expression: &MathExpression,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    match expression {
        // A lone run is still a list of atoms (`-3`, `a+b`).
        MathExpression::Run(_) => layout_expressions(
            std::slice::from_ref(expression),
            fm,
            font_family,
            context,
            color,
            0.0,
            source_path,
            diagnostics,
        ),
        MathExpression::Fraction(value) => layout_fraction(
            value,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::Subscript(value) => layout_script(
            value,
            false,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::Superscript(value) => layout_script(
            value,
            true,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::SubSuperscript(value) => layout_sub_superscript(
            value,
            false,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::PreSubSuperscript(value) => layout_pre_sub_superscript(
            value,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::Radical(value) => layout_radical(
            value,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::Matrix(value) => layout_matrix(
            value,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::LowerLimit(value) => layout_limit(
            value,
            false,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::UpperLimit(value) => layout_limit(
            value,
            true,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::Nary(value) => layout_nary(
            value,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::Delimiter(value) => layout_delimiter(
            value,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::Accent(value) => layout_accent(
            value,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::BorderBox(value) => layout_border_box(
            value,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
        MathExpression::Bar(value) => layout_bar(
            value,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        ),
    }
}

/// A real equation box, including a visible writing area for empty placeholders.
#[allow(clippy::too_many_arguments)]
fn layout_border_box(
    value: &MathBorderBox,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let base = layout_argument(
        &value.base,
        fm,
        font_family,
        context,
        color,
        &format!("{source_path}/base"),
        diagnostics,
    )?;
    let padding = font_size * 0.18;
    let rule = font_size * RULE_EM;
    let base_ascent = base.ascent.max(font_size * 0.75);
    let base_descent = base.descent.max(font_size * 0.2);
    let width = base.width.max(font_size * 0.5) + 2.0 * padding + rule;
    let ascent = base_ascent + padding + rule / 2.0;
    let descent = base_descent + padding + rule / 2.0;
    let height = ascent + descent;
    let inset = rule / 2.0;
    let line = |x1, y1, x2, y2| PositionedElement::Line {
        start: Point { x: x1, y: y1 },
        end: Point { x: x2, y: y2 },
        width: rule,
        color,
        dash_pattern: None,
    };
    Ok(MeasuredMath {
        top_padding: 0.0,
        terminal_italic_advance: 0.0,
        width,
        ascent,
        descent,
        group: group(vec![
            translated(base.group, (width - base.width) / 2.0, ascent - base.ascent),
            line(inset, inset, width - inset, inset),
            line(width - inset, inset, width - inset, height - inset),
            line(width - inset, height - inset, inset, height - inset),
            line(inset, height - inset, inset, inset),
        ]),
    })
}

/// `m:bar`: the base with a rule drawn along its top or bottom edge.
#[allow(clippy::too_many_arguments)]
fn layout_bar(
    value: &MathBar,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let base = layout_argument(
        &value.base,
        fm,
        font_family,
        context,
        color,
        &format!("{source_path}/base"),
        diagnostics,
    )?;
    let gap = font_size * GAP_EM / 2.0;
    let rule = font_size * RULE_EM;
    let line = |y: f64| PositionedElement::Line {
        start: Point { x: 0.0, y },
        end: Point { x: base.width, y },
        width: rule,
        color,
        dash_pattern: None,
    };
    Ok(match value.position {
        BarPosition::Top => MeasuredMath {
            top_padding: 0.0,
            terminal_italic_advance: 0.0,
            width: base.width,
            ascent: base.ascent + gap + rule,
            descent: base.descent,
            group: group(vec![
                translated(base.group, 0.0, gap + rule),
                line(rule / 2.0),
            ]),
        },
        BarPosition::Bottom => MeasuredMath {
            top_padding: 0.0,
            terminal_italic_advance: 0.0,
            width: base.width,
            ascent: base.ascent,
            descent: base.descent + gap + rule,
            group: group(vec![
                line(base.ascent + base.descent + gap + rule / 2.0),
                translated(base.group, 0.0, 0.0),
            ]),
        },
    })
}

fn resolve_run_style_and_color(
    run: &MathRun,
    context: MathLayoutStyle,
    color: Color,
) -> (MathLayoutStyle, Color) {
    let context = if let Some(run_size) = run
        .r_pr
        .as_ref()
        .and_then(|rpr| rpr.sz)
        .and_then(|hp| finite_positive(hp.to_pt()))
    {
        let scale = if context.root_size > 0.0 {
            context.font_size / context.root_size
        } else {
            1.0
        };
        MathLayoutStyle {
            font_size: run_size * scale,
            ..context
        }
    } else {
        context
    };
    let color = run
        .r_pr
        .as_ref()
        .and_then(|rpr| rpr.color.as_deref())
        .filter(|hex| {
            *hex != "auto" && hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .map(Color::from_hex)
        .unwrap_or(color);
    (context, color)
}

fn layout_run(
    run: &MathRun,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let (context, color) = resolve_run_style_and_color(run, context, color);
    let font_size = context.font_size;
    let font_id = fm.resolve_font_for_text(font_family, false, false, &run.text)?;
    let data = fm.font_data(font_id)?;
    if !ttf_parser::Face::parse(&data.data, data.face_index)
        .ok()
        .is_some_and(|face| face.tables().math.is_some())
    {
        return layout_fallback_run(
            run,
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        );
    }
    let style = if run.properties.normal == Some(true) || run.properties.literal == Some(true) {
        MathStyle::Plain
    } else {
        run.properties.style.unwrap_or(MathStyle::Italic)
    };
    let bold = matches!(style, MathStyle::Bold | MathStyle::BoldItalic);
    let italic = matches!(style, MathStyle::Italic | MathStyle::BoldItalic);
    // Mathematical alphabets are glyph choices, not synthetic font slant. Use
    // them only when the requested physical face covers the complete run.
    if italic
        && !bold
        && run.text.chars().all(|c| {
            !c.is_alphabetic()
                || c.is_ascii_alphabetic()
                || matches!(
                    c,
                    'π' | 'α' | 'β' | 'θ' | 'λ' | 'μ' | 'σ' | 'ω' | 'ε' | 'ϕ' | 'φ' | '∂'
                )
        })
    {
        let mapped: String = run
            .text
            .chars()
            .map(|character| match character {
                'h' => 'ℎ',
                'A'..='Z' => {
                    char::from_u32(0x1d434 + character as u32 - 'A' as u32).unwrap_or(character)
                }
                'a'..='z' => {
                    char::from_u32(0x1d44e + character as u32 - 'a' as u32).unwrap_or(character)
                }
                'π' => '𝜋',
                'α' => '𝛼',
                'β' => '𝛽',
                'θ' => '𝜃',
                'λ' => '𝜆',
                'μ' => '𝜇',
                'σ' => '𝜎',
                'ω' => '𝜔',
                'ε' => '𝜀',
                'ϕ' => '𝜙',
                'φ' => '𝜑',
                '∂' => '𝜕',
                _ => character,
            })
            .collect();
        {
            let font_id = fm.resolve_font_for_text(font_family, false, false, &run.text)?;
            let shaped = fm.shape_text(font_id, &mapped, font_size)?;
            let data = fm.font_data(font_id)?;
            let has_math = ttf_parser::Face::parse(&data.data, data.face_index)
                .ok()
                .is_some_and(|face| face.tables().math.is_some());
            if has_math && !shaped.glyph_ids.contains(&0) {
                let mut measured = layout_text(
                    &mapped,
                    fm,
                    font_family,
                    context,
                    color,
                    false,
                    false,
                    source_path,
                    diagnostics,
                )?;
                if let Some(PositionedElement::Text(glyphs)) = measured.group.children.first_mut() {
                    let data = fm.font_data(glyphs.font_id)?;
                    if let Ok(face) = ttf_parser::Face::parse(&data.data, data.face_index)
                        && let Some(corrections) = face
                            .tables()
                            .math
                            .and_then(|math| math.glyph_info)
                            .and_then(|info| info.italic_corrections)
                        && mapped.chars().count() == glyphs.glyph_ids.len()
                    {
                        let logical: Vec<_> = run.text.chars().collect();
                        for (index, character) in logical.iter().copied().enumerate() {
                            let ordinary = character.is_ascii_alphabetic()
                                || matches!(
                                    character,
                                    'α' | 'β' | 'θ' | 'λ' | 'μ' | 'σ' | 'ω' | 'ε' | 'ϕ' | 'φ' | '∂'
                                );
                            let boundary = logical.get(index + 1).is_none_or(|next| {
                                matches!(
                                    next,
                                    '+' | '−'
                                        | '='
                                        | '×'
                                        | '⋅'
                                        | '÷'
                                        | '±'
                                        | '∓'
                                        | '∪'
                                        | '∩'
                                        | '≤'
                                        | '≥'
                                        | '≠'
                                        | '≈'
                                        | '≡'
                                        | '∼'
                                        | '∝'
                                        | '∈'
                                        | '⊂'
                                        | '⇒'
                                        | '←'
                                        | '\u{2009}'
                                        | '\u{2004}'
                                        | '\u{2001}'
                                )
                            });
                            if ordinary
                                && boundary
                                && let Some(value) =
                                    corrections.get(ttf_parser::GlyphId(glyphs.glyph_ids[index]))
                            {
                                let correction = f64::from(value.value) * font_size
                                    / f64::from(face.units_per_em());
                                glyphs.advances[index] += correction;
                                measured.width += correction;
                                if index + 1 == logical.len() {
                                    measured.terminal_italic_advance = correction;
                                }
                            }
                        }
                    }
                    glyphs.text.clone_from(&run.text);
                }
                return Ok(measured);
            }
        }
    }
    layout_text(
        &run.text,
        fm,
        font_family,
        context,
        color,
        bold,
        italic,
        source_path,
        diagnostics,
    )
}

/// One atom of a run in a face without a MATH table. Math italic applies to
/// letters only: digits, operators and punctuation stay upright, so `2x`
/// slants just `x`. Inter-atom spacing belongs to the list
/// (`layout_expressions`), not to the run.
fn layout_fallback_run(
    run: &MathRun,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let (context, color) = resolve_run_style_and_color(run, context, color);
    let style = if run.properties.normal == Some(true) || run.properties.literal == Some(true) {
        MathStyle::Plain
    } else {
        run.properties.style.unwrap_or(MathStyle::Italic)
    };
    let bold = matches!(style, MathStyle::Bold | MathStyle::BoldItalic);
    let italic = matches!(style, MathStyle::Italic | MathStyle::BoldItalic);
    let mut segments: Vec<(bool, String)> = Vec::new();
    for ch in run.text.chars() {
        let slanted = italic && ch.is_alphabetic();
        match segments.last_mut() {
            Some((last, segment)) if *last == slanted => segment.push(ch),
            _ => segments.push((slanted, ch.to_string())),
        }
    }
    if segments.is_empty() {
        segments.push((italic, String::new()));
    }
    let mut pieces = Vec::with_capacity(segments.len());
    for (slanted, segment) in &segments {
        pieces.push(layout_text(
            segment,
            fm,
            font_family,
            context,
            color,
            bold,
            *slanted,
            source_path,
            diagnostics,
        )?);
    }
    if pieces.len() == 1 {
        return Ok(pieces.pop().expect("one piece"));
    }
    Ok(layout_sequence(pieces))
}

fn typographic_space_em(ch: char) -> Option<f64> {
    Some(match ch {
        '\u{2000}' | '\u{2002}' => 0.5,
        '\u{2001}' | '\u{2003}' => 1.0,
        '\u{2004}' => 1.0 / 3.0,
        '\u{2005}' => 0.25,
        '\u{2006}' | '\u{2009}' => 1.0 / 6.0,
        '\u{2007}' => 0.5,
        '\u{2008}' => 0.25,
        '\u{200A}' => 1.0 / 18.0,
        '\u{200B}' | '\u{2062}' | '\u{2063}' | '\u{2064}' | '\u{FEFF}' => 0.0,
        '\u{202F}' => 0.2,
        '\u{205F}' => 4.0 / 18.0,
        _ => return None,
    })
}

/// TeX atom class of a formula character (TeXbook chapter 17). Inner
/// atoms (`\left…\right`, `\frac` in plain TeX) have no OfficeMath
/// counterpart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MathAtom {
    Ordinary,
    Operator,
    Binary,
    Relation,
    Open,
    Close,
    Punctuation,
}

impl MathAtom {
    /// Class of `chars[index]`; a comma between digits of one run is a
    /// decimal mark (`12,01`), not list punctuation.
    fn classify_at(chars: &[char], index: usize) -> Self {
        let ch = chars[index];
        if ch == ',' {
            let decimal = index > 0
                && chars[index - 1].is_ascii_digit()
                && chars.get(index + 1).is_some_and(char::is_ascii_digit);
            return if decimal {
                Self::Ordinary
            } else {
                Self::Punctuation
            };
        }
        Self::classify(ch)
    }

    fn classify(ch: char) -> Self {
        match ch {
            ',' | ';' => Self::Punctuation,
            '(' | '[' | '{' | '⟨' | '〈' | '⌊' | '⌈' | '⟦' | '⟮' | '⦃' | '⦅' => {
                Self::Open
            }
            ')' | ']' | '}' | '⟩' | '〉' | '⌋' | '⌉' | '⟧' | '⟯' | '⦄' | '⦆' | '!' | '?' => {
                Self::Close
            }
            '∑' | '∏' | '∐' | '∫' | '∬' | '∭' | '∮' | '∯' | '∰' | '⋀' | '⋁' | '⋂' | '⋃' | '⨀'
            | '⨁' | '⨂' | '⨄' | '⨆' | '⨌' => Self::Operator,
            '+' | '−' | '-' | '*' | '×' | '⋅' | '·' | '÷' | '±' | '∓' | '∗' | '∘' | '∙' | '∖'
            | '∧' | '∨' | '∩' | '∪' | '⊎' | '⊓' | '⊔' | '⊕' | '⊖' | '⊗' | '⊘' | '⊙' | '⊞' | '⊟'
            | '⊠' | '⊡' | '⋆' | '⋄' | '⋉' | '⋊' | '⊻' | '⊼' | '≀' | '†' | '‡' | '△' | '▽' | '◁'
            | '▷' | '∔' => Self::Binary,
            ':' | '=' | '≠' | '<' | '>' | '≤' | '≥' | '≦' | '≧' | '⩽' | '⩾' | '≮' | '≯' | '≰'
            | '≱' | '≲' | '≳' | '≶' | '≷' | '≪' | '≫' | '≺' | '≻' | '⪯' | '⪰' | '≈' | '≉' | '≐'
            | '≡' | '≢' | '∼' | '≃' | '≅' | '≇' | '≍' | '≔' | '≕' | '≜' | '≝' | '≟' | '∝' | '∶'
            | '∷' | '∈' | '∉' | '∋' | '∌' | '⊂' | '⊃' | '⊆' | '⊇' | '⊄' | '⊅' | '⊈' | '⊉' | '⊊'
            | '⊋' | '⊏' | '⊐' | '⊑' | '⊒' | '∣' | '∤' | '∥' | '∦' | '⊥' | '⊢' | '⊣' | '⊨' | '⋈'
            | '⌢' | '⌣' => Self::Relation,
            // Arrows, long arrows and supplemental arrows are relations.
            '\u{2190}'..='\u{21FF}' | '\u{27F0}'..='\u{27FF}' | '\u{2900}'..='\u{297F}' => {
                Self::Relation
            }
            _ => Self::Ordinary,
        }
    }

    fn spacer(width: f64) -> MeasuredMath {
        MeasuredMath {
            width,
            ascent: 0.0,
            descent: 0.0,
            group: group(Vec::new()),
            top_padding: 0.0,
            terminal_italic_advance: 0.0,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_text(
    text: &str,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    bold: bool,
    italic: bool,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let family = font_family
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_MATH_FONT);
    // Typographic spaces (`\,` → U+2009, `\;` → U+2005 …) are fixed-width
    // gaps, not glyphs: fonts rarely carry them and would draw a .notdef box.
    if text.chars().any(|ch| typographic_space_em(ch).is_some()) {
        let mut pieces = Vec::new();
        let mut current = String::new();
        for ch in text.chars() {
            if let Some(em) = typographic_space_em(ch) {
                if !current.is_empty() {
                    pieces.push(layout_text(
                        &std::mem::take(&mut current),
                        fm,
                        font_family,
                        context,
                        color,
                        bold,
                        italic,
                        source_path,
                        diagnostics,
                    )?);
                }
                pieces.push(MeasuredMath {
                    width: font_size * em,
                    ..MeasuredMath::empty()
                });
            } else {
                current.push(ch);
            }
        }
        if !current.is_empty() {
            pieces.push(layout_text(
                &current,
                fm,
                font_family,
                context,
                color,
                bold,
                italic,
                source_path,
                diagnostics,
            )?);
        }
        return Ok(layout_sequence(pieces));
    }
    // Formula runs mix digits and letters with symbols the math font may
    // lack (`267⋅35`). Falling back per run would draw the digits with the
    // symbol font; segment by coverage so each part keeps its best font.
    let primary = fm.resolve_font(Some(family), bold, italic)?;
    let mut segments: Vec<(bool, String)> = Vec::new();
    for ch in text.chars() {
        let covered = fm.font_covers(primary, ch);
        match segments.last_mut() {
            Some((last, segment)) if *last == covered => segment.push(ch),
            _ => segments.push((covered, ch.to_string())),
        }
    }
    if segments.len() > 1 {
        let mut pieces = Vec::with_capacity(segments.len());
        for (_, segment) in &segments {
            pieces.push(layout_text(
                segment,
                fm,
                font_family,
                context,
                color,
                bold,
                italic,
                source_path,
                diagnostics,
            )?);
        }
        return Ok(layout_sequence(pieces));
    }
    let font_id = fm.resolve_font_for_text(Some(family), bold, italic, text)?;
    let mut shaped = fm.shape_text(font_id, text, font_size)?;
    let metrics = fm.metrics(font_id, font_size)?;
    let data = fm.font_data(font_id)?;
    let math_alphabet_covered = ttf_parser::Face::parse(&data.data, data.face_index)
        .ok()
        .is_some_and(|face| face.tables().math.is_some());
    if context.script_level > 0
        && let Ok(face) = ttf_parser::Face::parse(&data.data, data.face_index)
    {
        let original = shaped.glyph_ids.clone();
        apply_script_alternates(&face, context.script_level, &mut shaped.glyph_ids);
        let em = font_size / f64::from(face.units_per_em());
        for (index, (old, new)) in original.iter().zip(&shaped.glyph_ids).enumerate() {
            let difference = (f64::from(
                face.glyph_hor_advance(ttf_parser::GlyphId(*new))
                    .unwrap_or(0),
            ) - f64::from(
                face.glyph_hor_advance(ttf_parser::GlyphId(*old))
                    .unwrap_or(0),
            )) * em;
            if let Some(advance) = shaped.advances.get_mut(index) {
                *advance += difference;
                shaped.width += difference;
            }
        }
    }
    if shaped.glyph_ids.contains(&0) {
        diagnostics.push(Diagnostic {
            message: format!("OfficeMath text at {source_path} contains an unavailable glyph"),
        });
    }
    Ok(horizontally_scaled(
        MeasuredMath {
            terminal_italic_advance: 0.0,
            top_padding: 0.0,
            width: shaped.width.max(0.0),
            ascent: metrics.ascent.max(0.0),
            descent: metrics.descent.max(0.0),
            group: group(vec![PositionedElement::Text(GlyphRun {
                origin: Point {
                    x: 0.0,
                    y: metrics.ascent.max(0.0),
                },
                font_id,
                font_size,
                glyph_ids: shaped.glyph_ids,
                advances: shaped.advances,
                text: text.to_owned(),
                source: None,
                color,
                bold,
                italic,
                field_kind: None,
                field_source: None,
                note: None,
                note_reference_source: None,
                tab_aligned: None,
            })]),
        },
        if math_alphabet_covered {
            1.0
        } else {
            MATH_TEXT_X_SCALE
        },
    ))
}

#[allow(clippy::too_many_arguments)]
fn layout_fraction(
    value: &MathFraction,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let font_id = fm.resolve_font_for_text(font_family, false, false, "+")?;
    let font_data = fm.font_data(font_id)?;
    let face = ttf_parser::Face::parse(&font_data.data, font_data.face_index).ok();
    let constants = face
        .as_ref()
        .and_then(|face| face.tables().math)
        .and_then(|math| math.constants);
    let em = face
        .as_ref()
        .map_or(0.0, |face| font_size / f64::from(face.units_per_em()));
    let child_size = font_size;
    let numerator = layout_argument(
        &value.numerator,
        fm,
        font_family,
        context.with_size(child_size),
        color,
        &format!("{source_path}/numerator"),
        diagnostics,
    )?;
    let denominator = layout_argument(
        &value.denominator,
        fm,
        font_family,
        context.with_size(child_size).cramped(),
        color,
        &format!("{source_path}/denominator"),
        diagnostics,
    )?;
    if matches!(
        value.fraction_type,
        FractionType::Linear | FractionType::Skewed
    ) {
        let slash = layout_text(
            "/",
            fm,
            font_family,
            context,
            color,
            false,
            false,
            source_path,
            diagnostics,
        )?;
        return Ok(layout_sequence(vec![numerator, slash, denominator]));
    }
    let direct_bar = value.numerator.expressions.iter().chain(&value.denominator.expressions)
        .any(|expression| matches!(expression, MathExpression::Fraction(fraction) if fraction.fraction_type == FractionType::Bar));
    let padding = if constants.is_some() && value.fraction_type == FractionType::Bar {
        // Observed nested-bar clearance is atom glue, not a MATH table constant.
        if direct_bar {
            font_size * 2.0 / 18.0
        } else {
            0.0
        }
    } else {
        font_size * 0.06
    };
    let width = numerator.width.max(denominator.width) + padding * 2.0;
    let numerator_x = (width - numerator.width) / 2.0;
    let denominator_x = (width - denominator.width) / 2.0;
    let (rule, rule_y, ascent, descent, numerator_y, denominator_y) = if let Some(c) = constants {
        let rule = if value.fraction_type == FractionType::NoBar {
            0.0
        } else {
            f64::from(c.fraction_rule_thickness().value).max(0.0) * em
        };
        let axis = f64::from(c.axis_height().value) * em;
        let numerator_ink = ink_bounds(&numerator, fm);
        let denominator_ink = ink_bounds(&denominator, fm);
        let (up, down, num_gap, den_gap) = if context.display {
            (
                c.fraction_numerator_display_style_shift_up().value,
                c.fraction_denominator_display_style_shift_down().value,
                c.fraction_num_display_style_gap_min().value,
                c.fraction_denom_display_style_gap_min().value,
            )
        } else {
            (
                c.fraction_numerator_shift_up().value,
                c.fraction_denominator_shift_down().value,
                c.fraction_numerator_gap_min().value,
                c.fraction_denominator_gap_min().value,
            )
        };
        let up = (f64::from(up) * em).max(
            numerator_ink.y + numerator_ink.height - numerator.ascent
                + axis
                + rule / 2.0
                + f64::from(num_gap).max(0.0) * em,
        );
        let down = (f64::from(down) * em).max(
            -axis + rule / 2.0 + f64::from(den_gap).max(0.0) * em - denominator_ink.y
                + denominator.ascent,
        );
        let ascent = (up + numerator.ascent).max(axis + rule / 2.0).max(0.0);
        let descent = (down + denominator.descent).max(0.0);
        (
            rule,
            ascent - axis,
            ascent,
            descent,
            ascent - up - numerator.ascent,
            ascent + down - denominator.ascent,
        )
    } else {
        // Preserve the fork's clearance between complete child boxes. This
        // also protects empty writing boxes and tall nested non-MATH content.
        let rule = font_size * RULE_EM;
        let ascent = numerator.height() + font_size * 0.55 + rule / 2.0;
        let denominator_y = ascent - font_size * 0.36;
        let rule_y = (numerator.height() + denominator_y) / 2.0;
        (
            rule,
            rule_y,
            ascent,
            (denominator_y + denominator.height() - ascent).max(0.0),
            0.0,
            denominator_y,
        )
    };
    let mut children = vec![
        translated(numerator.group, numerator_x, numerator_y),
        translated(denominator.group, denominator_x, denominator_y),
    ];
    if value.fraction_type != FractionType::NoBar {
        children.push(PositionedElement::Line {
            start: Point {
                x: padding / 2.0,
                y: rule_y,
            },
            end: Point {
                x: width - padding / 2.0,
                y: rule_y,
            },
            width: rule,
            color,
            dash_pattern: None,
        });
    }
    Ok(MeasuredMath {
        terminal_italic_advance: 0.0,
        top_padding: numerator.top_padding,
        width,
        ascent,
        descent,
        group: group(children),
    })
}

#[allow(clippy::too_many_arguments)]
fn layout_script(
    value: &MathScript,
    superscript: bool,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let script_context = math_script_context(fm, font_family, context, 1)?;
    let base = layout_argument(
        &value.base,
        fm,
        font_family,
        context,
        color,
        &format!("{source_path}/base"),
        diagnostics,
    )?;
    let script = layout_argument(
        &value.script,
        fm,
        font_family,
        if superscript {
            script_context
        } else {
            script_context.cramped()
        },
        color,
        &format!("{source_path}/script"),
        diagnostics,
    )?;
    layout_script_pair(base, script, superscript, context, fm, font_family)
}

fn layout_script_pair(
    base: MeasuredMath,
    script: MeasuredMath,
    superscript: bool,
    context: MathLayoutStyle,
    fm: &mut FontManager,
    font_family: Option<&str>,
) -> Result<MeasuredMath> {
    let base = base.for_script_attachment();
    let font_size = context.font_size;
    let empty = MeasuredMath::empty();
    let (down, up) = if superscript {
        script_shifts(&base, &empty, &script, fm, font_family, context)?
    } else {
        script_shifts(&base, &script, &empty, fm, font_family, context)?
    };
    let shift = if superscript { up } else { down };
    let (ascent, descent, script_baseline) = if superscript {
        (
            base.ascent.max(shift + script.ascent),
            base.descent.max((script.descent - shift).max(0.0)),
            -shift,
        )
    } else {
        (
            base.ascent.max((script.ascent - shift).max(0.0)),
            base.descent.max(shift + script.descent),
            shift,
        )
    };
    let base_y = ascent - base.ascent;
    let script_y = ascent + script_baseline - script.ascent;
    let correction = italic_correction(&base, fm);
    let gap = if superscript {
        correction.unwrap_or(font_size * GAP_EM / 2.0)
    } else {
        correction.map_or(font_size * GAP_EM / 2.0, |_| 0.0)
    };
    let after = space_after_script(fm, font_family, font_size)?;
    Ok(MeasuredMath {
        terminal_italic_advance: 0.0,
        top_padding: if script_y < base_y {
            script.top_padding
        } else {
            base.top_padding
        },
        width: base.width + gap + script.width + after,
        ascent,
        descent,
        group: group(vec![
            translated(base.group, 0.0, base_y),
            translated(script.group, base.width + gap, script_y),
        ]),
    })
}

#[allow(clippy::too_many_arguments)]
fn layout_sub_superscript(
    value: &MathSubSuperscript,
    pre: bool,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    layout_three_part_script(
        &value.base,
        &value.subscript,
        &value.superscript,
        pre,
        fm,
        font_family,
        context,
        color,
        source_path,
        diagnostics,
    )
}

#[allow(clippy::too_many_arguments)]
fn layout_pre_sub_superscript(
    value: &MathPreSubSuperscript,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    layout_three_part_script(
        &value.base,
        &value.subscript,
        &value.superscript,
        true,
        fm,
        font_family,
        context,
        color,
        source_path,
        diagnostics,
    )
}

#[allow(clippy::too_many_arguments)]
fn layout_three_part_script(
    base_value: &MathArgument,
    subscript_value: &MathArgument,
    superscript_value: &MathArgument,
    pre: bool,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let script_context = math_script_context(fm, font_family, context, 1)?;
    let base = layout_argument(
        base_value,
        fm,
        font_family,
        context,
        color,
        &format!("{source_path}/base"),
        diagnostics,
    )?;
    let subscript = layout_argument(
        subscript_value,
        fm,
        font_family,
        script_context,
        color,
        &format!("{source_path}/subscript"),
        diagnostics,
    )?;
    let superscript = layout_argument(
        superscript_value,
        fm,
        font_family,
        script_context,
        color,
        &format!("{source_path}/superscript"),
        diagnostics,
    )?;
    let shifts = script_shifts(&base, &subscript, &superscript, fm, font_family, context)?;
    let correction = italic_correction(&base, fm);
    let after = space_after_script(fm, font_family, context.font_size)?;
    let mut measured = layout_measured_scripts(
        base,
        subscript,
        superscript,
        pre,
        context,
        shifts,
        correction,
    );
    measured.width += after;
    Ok(measured)
}

fn layout_measured_scripts(
    base: MeasuredMath,
    subscript: MeasuredMath,
    superscript: MeasuredMath,
    pre: bool,
    context: MathLayoutStyle,
    shifts: (f64, f64),
    correction: Option<f64>,
) -> MeasuredMath {
    let base = if pre {
        base
    } else {
        base.for_script_attachment()
    };
    let font_size = context.font_size;
    let (subscript_shift, superscript_shift) = shifts;
    let ascent = base.ascent.max(superscript_shift + superscript.ascent);
    let descent = base.descent.max(subscript_shift + subscript.descent);
    let script_width = subscript
        .width
        .max(superscript.width + correction.unwrap_or(0.0));
    let gap = correction.map_or(font_size * GAP_EM / 2.0, |_| 0.0);
    let upper_correction = correction.unwrap_or(0.0);
    let (script_x, base_x) = if pre {
        (0.0, script_width + gap)
    } else {
        (base.width + gap, 0.0)
    };
    MeasuredMath {
        terminal_italic_advance: 0.0,
        top_padding: if superscript_shift + superscript.ascent > base.ascent {
            superscript.top_padding
        } else {
            base.top_padding
        },
        width: base.width + gap + script_width,
        ascent,
        descent,
        group: group(vec![
            translated(base.group, base_x, ascent - base.ascent),
            translated(
                superscript.group,
                script_x + upper_correction,
                ascent - superscript_shift - superscript.ascent,
            ),
            translated(
                subscript.group,
                script_x,
                ascent + subscript_shift - subscript.ascent,
            ),
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_radical(
    value: &MathRadical,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let base = layout_argument(
        &value.base,
        fm,
        font_family,
        context.cramped(),
        color,
        &format!("{source_path}/base"),
        diagnostics,
    )?;
    let font_id = fm.resolve_font_for_text(font_family, false, false, "√")?;
    let data = fm.font_data(font_id)?;
    let face = ttf_parser::Face::parse(&data.data, data.face_index).ok();
    if let Some((face, c)) = face
        .as_ref()
        .and_then(|face| Some((face, face.tables().math?.constants?)))
    {
        let em = font_size / f64::from(face.units_per_em());
        let ink = ink_bounds(&base, fm);
        let gap = f64::from(if context.display {
            c.radical_display_style_vertical_gap().value
        } else {
            c.radical_vertical_gap().value
        })
        .max(0.0)
            * em;
        let extra = f64::from(c.radical_extra_ascender().value).max(0.0) * em;
        let rule = f64::from(c.radical_rule_thickness().value).max(0.0) * em;
        if let Some(root) = layout_math_variant(
            "√",
            fm,
            font_family,
            context,
            color,
            Some(ink.height + gap + rule),
            source_path,
            diagnostics,
        )? {
            let root_ink = ink_bounds(&root, fm);
            let degree = if value.hide_degree {
                MeasuredMath::empty()
            } else {
                let degree_context = math_script_context(fm, font_family, context, 2)?;
                layout_argument(
                    &value.degree,
                    fm,
                    font_family,
                    degree_context,
                    color,
                    &format!("{source_path}/degree"),
                    diagnostics,
                )?
            };
            let before = f64::from(c.radical_kern_before_degree().value) * em;
            let after = f64::from(c.radical_kern_after_degree().value) * em;
            let root_x = if value.hide_degree {
                0.0
            } else {
                (before + degree.width + after).max(0.0)
            };
            let base_x = root_x + root.width;
            let rise = (gap + rule + extra - ink.y).max(0.0);
            let base_y = rise;
            let rule_y = base_y + ink.y - gap - rule / 2.0;
            let root_y = rule_y - rule / 2.0 - root_ink.y;
            let ascent = base_y + base.ascent;
            let height = (base_y + base.height()).max(root_y + root.height());
            let mut children = vec![
                translated(root.group, root_x, root_y),
                translated(base.group, base_x, base_y),
                PositionedElement::Line {
                    start: Point {
                        x: base_x,
                        y: rule_y,
                    },
                    end: Point {
                        x: base_x + base.width,
                        y: rule_y,
                    },
                    width: rule,
                    color,
                    dash_pattern: None,
                },
            ];
            if !value.hide_degree {
                let degree_y = (root_y
                    + root_ink.y
                    + root_ink.height
                        * (1.0 - f64::from(c.radical_degree_bottom_raise_percent()) / 100.0)
                    - degree.height())
                .max(0.0);
                children.push(translated(degree.group, before.max(0.0), degree_y));
            }
            return Ok(MeasuredMath {
                terminal_italic_advance: 0.0,
                top_padding: extra,
                width: base_x + base.width,
                ascent,
                descent: (height - ascent).max(0.0),
                group: group(children),
            });
        }
    }
    let root = layout_text(
        "√",
        fm,
        font_family,
        context,
        color,
        false,
        false,
        source_path,
        diagnostics,
    )?;
    let gap = font_size * GAP_EM;
    let rule = font_size * RULE_EM;
    let target_height = base.height() + gap + rule;
    let root = vertically_scaled(root, target_height);
    let degree_context = math_script_context(fm, font_family, context, 2)?;
    let degree = if value.hide_degree {
        MeasuredMath::empty()
    } else {
        layout_argument(
            &value.degree,
            fm,
            font_family,
            degree_context,
            color,
            &format!("{source_path}/degree"),
            diagnostics,
        )?
    };
    let degree_overlap = degree.width * 0.35;
    let root_x = (degree.width - degree_overlap).max(0.0);
    let base_x = root_x + root.width;
    let ascent = root.ascent.max(base.ascent + gap + rule);
    let descent = root.descent.max(base.descent);
    let base_y = ascent - base.ascent;
    let mut children = vec![
        translated(root.group, root_x, ascent - root.ascent),
        translated(base.group, base_x, base_y),
        PositionedElement::Line {
            start: Point {
                x: base_x,
                y: base_y - gap / 2.0,
            },
            end: Point {
                x: base_x + base.width,
                y: base_y - gap / 2.0,
            },
            width: rule,
            color,
            dash_pattern: None,
        },
    ];
    if degree.width > 0.0 {
        children.push(translated(degree.group, 0.0, 0.0));
    }
    Ok(horizontally_scaled(
        MeasuredMath {
            terminal_italic_advance: 0.0,
            top_padding: 0.0,
            width: base_x + base.width,
            ascent,
            descent,
            group: group(children),
        },
        0.9,
    ))
}

#[allow(clippy::too_many_arguments)]
fn layout_matrix(
    value: &MathMatrix,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    if value.rows.is_empty() {
        return Ok(MeasuredMath::empty());
    }
    let column_count = value
        .rows
        .iter()
        .map(|row| row.cells.len())
        .max()
        .unwrap_or(0);
    let mut rows = Vec::with_capacity(value.rows.len());
    let mut column_widths = vec![0.0_f64; column_count];
    for (row_index, row) in value.rows.iter().enumerate() {
        let mut cells = Vec::with_capacity(row.cells.len());
        for (column_index, cell) in row.cells.iter().enumerate() {
            let measured = layout_argument(
                cell,
                fm,
                font_family,
                context,
                color,
                &format!("{source_path}/row/{row_index}/cell/{column_index}"),
                diagnostics,
            )?;
            column_widths[column_index] = column_widths[column_index].max(measured.width);
            cells.push(measured);
        }
        rows.push(cells);
    }
    let column_gap = value
        .properties
        .column_spacing
        .map_or(font_size * 1.06, |value| value as f64 / 20.0);
    let row_gap = value
        .properties
        .row_spacing
        .map_or(0.0, |value| value as f64 / 20.0);
    let width =
        column_widths.iter().sum::<f64>() + column_gap * column_count.saturating_sub(1) as f64;
    let row_metrics = rows
        .iter()
        .map(|row| {
            (
                row.iter().map(|cell| cell.ascent).fold(0.0, f64::max),
                row.iter().map(|cell| cell.descent).fold(0.0, f64::max),
            )
        })
        .collect::<Vec<_>>();
    let height = row_metrics
        .iter()
        .map(|(ascent, descent)| ascent + descent)
        .sum::<f64>()
        + row_gap * rows.len().saturating_sub(1) as f64;
    let ascent = match value.properties.base_justification {
        Some(MatrixBaseJustification::Top) => row_metrics[0].0,
        Some(MatrixBaseJustification::Bottom) => {
            height - row_metrics.last().map_or(0.0, |(_, descent)| *descent)
        }
        Some(MatrixBaseJustification::Center) | None => {
            let (row_ascent, row_descent) = row_metrics[0];
            height / 2.0 + (row_ascent - row_descent) / 2.0
        }
    };
    let mut children = Vec::new();
    let mut y = 0.0;
    for (row, (row_ascent, row_descent)) in rows.into_iter().zip(row_metrics) {
        let mut x = 0.0;
        for (column_index, cell) in row.into_iter().enumerate() {
            let cell_x = x + (column_widths[column_index] - cell.width) / 2.0;
            children.push(translated(cell.group, cell_x, y + row_ascent - cell.ascent));
            x += column_widths[column_index] + column_gap;
        }
        y += row_ascent + row_descent + row_gap;
    }
    Ok(MeasuredMath {
        terminal_italic_advance: 0.0,
        top_padding: 0.0,
        width,
        ascent,
        descent: height - ascent,
        group: group(children),
    })
}

#[allow(clippy::too_many_arguments)]
fn layout_limit(
    value: &MathLimit,
    upper: bool,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let script_context = math_script_context(fm, font_family, context, 1)?;
    let base = layout_argument(
        &value.base,
        fm,
        font_family,
        context,
        color,
        &format!("{source_path}/base"),
        diagnostics,
    )?;
    let limit = layout_argument(
        &value.limit,
        fm,
        font_family,
        script_context,
        color,
        &format!("{source_path}/limit"),
        diagnostics,
    )?;
    let gap = font_size * LIMIT_GAP_EM;
    let width = base.width.max(limit.width);
    if upper {
        let limit_height = limit.height();
        let ascent = limit.height() + gap + base.ascent;
        Ok(MeasuredMath {
            terminal_italic_advance: 0.0,
            top_padding: 0.0,
            width,
            ascent,
            descent: base.descent,
            group: group(vec![
                translated(limit.group, (width - limit.width) / 2.0, 0.0),
                translated(base.group, (width - base.width) / 2.0, limit_height + gap),
            ]),
        })
    } else {
        let ascent = base.ascent;
        let base_height = base.height();
        Ok(MeasuredMath {
            terminal_italic_advance: 0.0,
            top_padding: 0.0,
            width,
            ascent,
            descent: base.descent + gap + limit.height(),
            group: group(vec![
                translated(base.group, (width - base.width) / 2.0, 0.0),
                translated(limit.group, (width - limit.width) / 2.0, base_height + gap),
            ]),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_nary(
    value: &MathNary,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let script_context = math_script_context(fm, font_family, context, 1)?;
    let operator_text = if value.character.is_empty() {
        "∫"
    } else {
        value.character.as_str()
    };
    let operator = layout_text(
        operator_text,
        fm,
        font_family,
        context,
        color,
        false,
        false,
        source_path,
        diagnostics,
    )?;
    let operator = if value.grow == Some(false) {
        operator
    } else if let Some(variant) = layout_math_variant(
        operator_text,
        fm,
        font_family,
        context,
        color,
        None,
        source_path,
        diagnostics,
    )? {
        variant
    } else {
        horizontally_scaled(operator, NARY_OPERATOR_X_SCALE)
    };
    let base = layout_argument(
        &value.base,
        fm,
        font_family,
        context,
        color,
        &format!("{source_path}/base"),
        diagnostics,
    )?;
    let under_over = value.limit_location == Some(LimitLocation::UnderOver);
    let mut subscript = MeasuredMath::empty();
    let mut superscript = MeasuredMath::empty();
    if !value.hide_subscript && !value.subscript.expressions.is_empty() {
        subscript = layout_argument(
            &value.subscript,
            fm,
            font_family,
            script_context,
            color,
            &format!("{source_path}/subscript"),
            diagnostics,
        )?;
    }
    if !value.hide_superscript && !value.superscript.expressions.is_empty() {
        superscript = layout_argument(
            &value.superscript,
            fm,
            font_family,
            script_context,
            color,
            &format!("{source_path}/superscript"),
            diagnostics,
        )?;
    }
    let decorated = if under_over {
        let mut decorated = operator;
        if subscript.width > 0.0 {
            decorated = stack_below(decorated, subscript, font_size);
        }
        if superscript.width > 0.0 {
            decorated = stack_above(decorated, superscript, font_size);
        }
        decorated
    } else if subscript.width == 0.0 && superscript.width == 0.0 {
        operator
    } else {
        // Both limits attach to the operator, never to the already decorated
        // lower-limit group, whose width includes the lower script.
        let shifts = script_shifts(
            &operator,
            &subscript,
            &superscript,
            fm,
            font_family,
            context,
        )?;
        let correction = italic_correction(&operator, fm);
        let after = space_after_script(fm, font_family, font_size)?;
        let mut measured = layout_measured_scripts(
            operator,
            subscript,
            superscript,
            false,
            context,
            shifts,
            correction,
        );
        if let Some(correction) = correction {
            for child in measured.group.children.iter_mut().skip(1) {
                if let PositionedElement::Group(group) = child {
                    group.transform.e -= correction;
                }
            }
            measured.width -= correction;
        }
        measured.width += after;
        measured
    };
    Ok(layout_sequence(vec![decorated, base]))
}

fn stack_above(base: MeasuredMath, limit: MeasuredMath, font_size: f64) -> MeasuredMath {
    let gap = font_size * NARY_UPPER_GAP_EM;
    let width = base.width.max(limit.width);
    let limit_height = limit.height();
    let ascent = limit_height + gap + base.ascent;
    MeasuredMath {
        terminal_italic_advance: 0.0,
        top_padding: 0.0,
        width,
        ascent,
        descent: base.descent,
        group: group(vec![
            translated(limit.group, (width - limit.width) / 2.0, 0.0),
            translated(base.group, (width - base.width) / 2.0, limit_height + gap),
        ]),
    }
}

fn stack_below(base: MeasuredMath, limit: MeasuredMath, font_size: f64) -> MeasuredMath {
    let gap = font_size * NARY_LOWER_GAP_EM;
    let width = base.width.max(limit.width);
    let base_height = base.height();
    MeasuredMath {
        terminal_italic_advance: 0.0,
        top_padding: 0.0,
        width,
        ascent: base.ascent,
        descent: base.descent + gap + limit.height(),
        group: group(vec![
            translated(base.group, (width - base.width) / 2.0, 0.0),
            translated(limit.group, (width - limit.width) / 2.0, base_height + gap),
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_delimiter(
    value: &MathDelimiter,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let mut arguments = Vec::new();
    for (index, argument) in value.arguments.iter().enumerate() {
        if index > 0 && !value.separator_character.is_empty() {
            arguments.push(layout_text(
                &value.separator_character,
                fm,
                font_family,
                context,
                color,
                false,
                false,
                source_path,
                diagnostics,
            )?);
        }
        arguments.push(layout_argument(
            argument,
            fm,
            font_family,
            context,
            color,
            &format!("{source_path}/argument/{index}"),
            diagnostics,
        )?);
    }
    let contents = layout_sequence(arguments);
    let target_height = if value.grow == Some(false) {
        font_size
    } else {
        contents.height() * 1.08
    };
    // Scaled fences must share the content's vertical centre, not the
    // original glyph's baseline ratio (which leaves tall matrices exposed).
    let center_delimiter = |mut delimiter: MeasuredMath| {
        if value.grow != Some(false) {
            let extra = (delimiter.height() - contents.height()) / 2.0;
            delimiter.ascent = contents.ascent + extra;
            delimiter.descent = contents.descent + extra;
        }
        delimiter
    };
    let mut pieces = Vec::new();
    if !value.begin_character.is_empty() {
        pieces.push(center_delimiter(vertically_scaled(
            layout_text(
                &value.begin_character,
                fm,
                font_family,
                context,
                color,
                false,
                false,
                source_path,
                diagnostics,
            )?,
            target_height,
        )));
    }
    if !value.end_character.is_empty() {
        pieces.push(center_delimiter(vertically_scaled(
            layout_text(
                &value.end_character,
                fm,
                font_family,
                context,
                color,
                false,
                false,
                source_path,
                diagnostics,
            )?,
            target_height,
        )));
    }
    pieces.insert(usize::from(!value.begin_character.is_empty()), contents);
    Ok(layout_sequence(pieces))
}

#[allow(clippy::too_many_arguments)]
fn layout_accent(
    value: &MathAccent,
    fm: &mut FontManager,
    font_family: Option<&str>,
    context: MathLayoutStyle,
    color: Color,
    source_path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MeasuredMath> {
    let font_size = context.font_size;
    let accent_text = if value.character.is_empty() {
        "̂"
    } else {
        value.character.as_str()
    };
    if matches!(accent_text, "¯" | "‾" | "̄" | "̅" | "̲") {
        return layout_bar(
            &MathBar::new(
                if accent_text == "̲" {
                    BarPosition::Bottom
                } else {
                    BarPosition::Top
                },
                value.base.clone(),
            ),
            fm,
            font_family,
            context,
            color,
            source_path,
            diagnostics,
        );
    }
    let script_context = math_script_context(fm, font_family, context, 1)?;
    let base = layout_argument(
        &value.base,
        fm,
        font_family,
        context,
        color,
        &format!("{source_path}/base"),
        diagnostics,
    )?;
    // Combining vector arrows have no standalone glyph in the bundled fonts.
    // Draw the shaft and heads above the complete base, independent of fonts.
    if matches!(accent_text, "⃗" | "⃖" | "⃡" | "→" | "←" | "↔") {
        let rule = font_size * RULE_EM;
        let head = font_size * 0.18;
        let width = base.width.max(head * 3.0);
        let mid = head + rule / 2.0;
        let raise = head * 2.0 + rule + font_size * GAP_EM / 2.0;
        let line = |x1, y1, x2, y2| PositionedElement::Line {
            start: Point { x: x1, y: y1 },
            end: Point { x: x2, y: y2 },
            width: rule,
            color,
            dash_pattern: None,
        };
        let mut children = vec![line(rule / 2.0, mid, width - rule / 2.0, mid)];
        if matches!(accent_text, "⃗" | "⃡" | "→" | "↔") {
            children.push(line(
                width - head - rule / 2.0,
                mid - head,
                width - rule / 2.0,
                mid,
            ));
            children.push(line(
                width - head - rule / 2.0,
                mid + head,
                width - rule / 2.0,
                mid,
            ));
        }
        if matches!(accent_text, "⃖" | "⃡" | "←" | "↔") {
            children.push(line(head + rule / 2.0, mid - head, rule / 2.0, mid));
            children.push(line(head + rule / 2.0, mid + head, rule / 2.0, mid));
        }
        children.push(translated(base.group, (width - base.width) / 2.0, raise));
        return Ok(MeasuredMath {
            terminal_italic_advance: 0.0,
            top_padding: 0.0,
            width,
            ascent: base.ascent + raise,
            descent: base.descent,
            group: group(children),
        });
    }
    let accent = layout_text(
        accent_text,
        fm,
        font_family,
        script_context,
        color,
        false,
        false,
        source_path,
        diagnostics,
    )?;
    let width = base.width.max(accent.width);
    let accent_raise = font_size * 0.262;
    let ascent = base.ascent + accent_raise;
    Ok(MeasuredMath {
        terminal_italic_advance: 0.0,
        top_padding: 0.0,
        width,
        ascent,
        descent: base.descent.max(accent.descent),
        group: group(vec![
            translated(accent.group, (width - accent.width) / 2.0, 0.0),
            translated(base.group, (width - base.width) / 2.0, accent_raise),
        ]),
    })
}

fn vertically_scaled(value: MeasuredMath, target_height: f64) -> MeasuredMath {
    let height = value.height();
    if height <= 0.0 || target_height <= height {
        return value;
    }
    let scale = target_height / height;
    MeasuredMath {
        terminal_italic_advance: value.terminal_italic_advance,
        top_padding: value.top_padding * scale,
        width: value.width,
        ascent: value.ascent * scale,
        descent: value.descent * scale,
        group: GroupElement {
            transform: Transform {
                d: scale,
                ..Transform::IDENTITY
            },
            clip: None,
            opacity: 1.0,
            effects: Vec::new(),
            children: value.group.children,
        },
    }
}

fn horizontally_scaled(value: MeasuredMath, scale: f64) -> MeasuredMath {
    if scale <= 0.0 || (scale - 1.0).abs() <= f64::EPSILON {
        return value;
    }
    MeasuredMath {
        terminal_italic_advance: value.terminal_italic_advance * scale,
        top_padding: value.top_padding,
        width: value.width * scale,
        ascent: value.ascent,
        descent: value.descent,
        group: GroupElement {
            transform: Transform {
                a: scale,
                ..Transform::IDENTITY
            },
            clip: None,
            opacity: 1.0,
            effects: Vec::new(),
            children: value.group.children,
        },
    }
}

fn layout_sequence(values: Vec<MeasuredMath>) -> MeasuredMath {
    layout_spaced_sequence(values, 0.0)
}

fn layout_spaced_sequence(values: Vec<MeasuredMath>, spacing: f64) -> MeasuredMath {
    if values.is_empty() {
        return MeasuredMath::empty();
    }
    let ascent = values.iter().map(|value| value.ascent).fold(0.0, f64::max);
    let descent = values.iter().map(|value| value.descent).fold(0.0, f64::max);
    let width = values.iter().map(|value| value.width).sum::<f64>()
        + spacing.max(0.0) * values.len().saturating_sub(1) as f64;
    let top_padding = values
        .iter()
        .max_by(|left, right| left.ascent.total_cmp(&right.ascent))
        .map_or(0.0, |value| value.top_padding);
    let terminal_italic_advance = values
        .last()
        .map_or(0.0, |value| value.terminal_italic_advance);
    let mut x = 0.0;
    let mut children = Vec::with_capacity(values.len());
    for value in values {
        children.push(translated(value.group, x, ascent - value.ascent));
        x += value.width + spacing.max(0.0);
    }
    MeasuredMath {
        terminal_italic_advance,
        top_padding,
        width,
        ascent,
        descent,
        group: group(children),
    }
}

fn group(children: Vec<PositionedElement>) -> GroupElement {
    GroupElement {
        transform: Transform::IDENTITY,
        clip: None,
        opacity: 1.0,
        effects: Vec::new(),
        children,
    }
}

fn translated(mut group: GroupElement, x: f64, y: f64) -> PositionedElement {
    group.transform = group.transform.then(Transform {
        e: x,
        f: y,
        ..Transform::IDENTITY
    });
    PositionedElement::Group(group)
}

fn finite_positive(value: f64) -> Option<f64> {
    (value.is_finite() && value > 0.0).then_some(value)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use oxml_layout::{InlineItem, LineBreakParams, LineItem, break_into_lines, walk};
    use rdocx_oxml::document::CT_Document;
    use rdocx_oxml::math::{
        CT_OMath, MathMatrixRow, MathNary, MathPreSubSuperscript, MathSubSuperscript,
    };
    use rdocx_oxml::styles::CT_Styles;

    use super::*;

    type Geometry = (f64, f64, f64);

    /// TeX medium space (`\medmuskip`, 4 mu) around a binary operator.
    const BINARY_OPERATOR_GAP_EM: f64 = 4.0 / 18.0;

    fn text(value: &str) -> MathArgument {
        MathArgument::text(value)
    }

    fn supported_expressions() -> Vec<MathExpression> {
        let mut nary = MathNary::new("∑", text("x"));
        nary.hide_subscript = false;
        nary.hide_superscript = false;
        nary.subscript = text("i=0");
        nary.superscript = text("n");
        nary.limit_location = Some(LimitLocation::UnderOver);
        vec![
            MathRun::new("x").into(),
            MathExpression::Fraction(MathFraction::new(text("1"), text("2"))),
            MathExpression::Subscript(MathScript::new(text("x"), text("i"))),
            MathExpression::Superscript(MathScript::new(text("x"), text("2"))),
            MathExpression::SubSuperscript(MathSubSuperscript::new(
                text("x"),
                text("i"),
                text("2"),
            )),
            MathExpression::PreSubSuperscript(MathPreSubSuperscript::new(
                text("X"),
                text("a"),
                text("b"),
            )),
            MathExpression::Radical(MathRadical::with_degree(text("3"), text("x"))),
            MathExpression::Matrix(MathMatrix::new(vec![
                MathMatrixRow::new(vec![text("a"), text("b")]),
                MathMatrixRow::new(vec![text("c"), text("d")]),
            ])),
            MathExpression::LowerLimit(MathLimit::new(text("lim"), text("0"))),
            MathExpression::UpperLimit(MathLimit::new(text("max"), text("n"))),
            MathExpression::Nary(nary),
            MathExpression::Delimiter(MathDelimiter::new("(", ")", vec![text("x"), text("y")])),
            MathExpression::Accent(MathAccent::new("̂", text("x"))),
        ]
    }

    fn deterministic_font_manager() -> FontManager {
        FontManager::new_deterministic().expect("bundled fonts")
    }

    fn layout_input(document: CT_Document) -> crate::LayoutInput {
        crate::LayoutInput {
            sequence_snapshot: None,
            document,
            automatic_hyphenation: false,
            mirror_margins: false,
            gutter_at_top: false,
            do_not_use_html_paragraph_auto_spacing: false,
            default_tab_stop: None,
            clamp_tabs_past_margin: false,
            legacy_table_positioning: false,
            modern_footnote_layout: false,
            footnote_layout_like_word8: false,
            math_properties: None,
            note_defaults: [None, None],
            revision_view: crate::RevisionView::Accepted,
            revision_style: crate::RevisionStyle::Plain,
            styles: CT_Styles::new_default(),
            numbering: None,
            story_part_names: Default::default(),
            story_bodies: Default::default(),
            headers: HashMap::new(),
            footers: HashMap::new(),
            images: HashMap::new(),
            charts: HashMap::new(),
            chart_theme: oxml_drawing::theme::CT_OfficeStyleSheet::office_default(),
            chart_color_map: oxml_drawing::color::ColorMap::default(),
            core_properties: None,
            hyperlink_urls: HashMap::new(),
            footnotes: None,
            endnotes: None,
            theme: None,
            fonts: Vec::new(),
            embedded_fonts: Vec::new(),
        }
    }

    fn fx235_font_with_table(tag: [u8; 4], table: Vec<u8>) -> Vec<u8> {
        let source = oxml_layout::bundled_fonts::bundled_font_data()
            .into_iter()
            .find(|(family, _)| *family == "Caladea")
            .unwrap()
            .1;
        let face = ttf_parser::Face::parse(source, 0).unwrap();
        let mut tables: Vec<_> = face
            .raw_face()
            .table_records
            .into_iter()
            .filter(|record| record.tag != ttf_parser::Tag::from_bytes(&tag))
            .map(|record| {
                (
                    record.tag.to_bytes(),
                    face.raw_face().table(record.tag).unwrap().to_vec(),
                )
            })
            .collect();
        tables.push((tag, table));
        tables.sort_by_key(|(tag, _)| *tag);
        let count = u16::try_from(tables.len()).unwrap();
        let mut font = vec![0; 12 + tables.len() * 16];
        font[..4].copy_from_slice(&0x00010000_u32.to_be_bytes());
        font[4..6].copy_from_slice(&count.to_be_bytes());
        for (index, (tag, data)) in tables.into_iter().enumerate() {
            while !font.len().is_multiple_of(4) {
                font.push(0);
            }
            let offset = u32::try_from(font.len()).unwrap();
            let length = u32::try_from(data.len()).unwrap();
            let row = 12 + index * 16;
            font[row..row + 4].copy_from_slice(&tag);
            font[row + 8..row + 12].copy_from_slice(&offset.to_be_bytes());
            font[row + 12..row + 16].copy_from_slice(&length.to_be_bytes());
            font.extend_from_slice(&data);
        }
        font
    }

    #[test]
    fn fx235_font_math_constants_control_axis_and_actual_ink_clearance() {
        let mut constants = vec![0; 214];
        for (offset, value) in [
            (0, 72_i16),
            (2, 60),
            (8, 100),
            (12, 250),
            (120, 700),
            (124, 900),
            (128, 600),
            (132, 800),
            (136, 100),
            (140, 150),
            (144, 50),
            (148, 100),
            (152, 50),
            (188, 50),
            (192, 100),
            (196, 50),
            (200, 75),
        ] {
            constants[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
        }
        let bundled = oxml_layout::bundled_fonts::bundled_font_data();
        let source = bundled
            .iter()
            .find(|(name, _)| *name == "Caladea")
            .unwrap()
            .1;
        let root = ttf_parser::Face::parse(source, 0)
            .unwrap()
            .glyph_index('√')
            .unwrap()
            .0;
        let mut math = vec![0, 1, 0, 0, 0, 10, 0, 0, 0, 224];
        math.extend_from_slice(&constants);
        for word in [0, 12, 0, 1, 0, 18, 1, 1, root, 0, 1, root, 2000] {
            math.extend_from_slice(&word.to_be_bytes());
        }
        let bytes = fx235_font_with_table(*b"MATH", math);
        let face = ttf_parser::Face::parse(&bytes, 0).unwrap();
        let c = face.tables().math.unwrap().constants.unwrap();
        let axis_units = f64::from(c.axis_height().value);
        let units = f64::from(face.units_per_em());
        let mut fm = FontManager::new_with_fonts(vec![("F-X235 math".into(), bytes)]);
        for size in [11.0, 22.0] {
            let fraction = layout_fraction(
                &MathFraction::new(text("S"), text("T")),
                &mut fm,
                Some("F-X235 math"),
                MathLayoutStyle::new(size, true),
                Color::BLACK,
                "fx235",
                &mut Vec::new(),
            )
            .unwrap();
            let numerator_width = layout_argument(
                &text("S"),
                &mut fm,
                Some("F-X235 math"),
                MathLayoutStyle::new(size, true),
                Color::BLACK,
                "fx247-numerator-width",
                &mut Vec::new(),
            )
            .unwrap()
            .width;
            let denominator_width = layout_argument(
                &text("T"),
                &mut fm,
                Some("F-X235 math"),
                MathLayoutStyle::new(size, true).cramped(),
                Color::BLACK,
                "fx247-denominator-width",
                &mut Vec::new(),
            )
            .unwrap()
            .width;
            assert!((fraction.width - numerator_width.max(denominator_width)).abs() < 1e-8);
            let mut no_bar = MathFraction::new(text("S"), text("T"));
            no_bar.fraction_type = FractionType::NoBar;
            let no_bar = layout_fraction(
                &no_bar,
                &mut fm,
                Some("F-X235 math"),
                MathLayoutStyle::new(size, true),
                Color::BLACK,
                "fx247-no-bar-clearance",
                &mut Vec::new(),
            )
            .unwrap();
            assert!((no_bar.width - fraction.width - 2.0 * size * 0.06).abs() < 1e-8);
            let nested_operand = MathArgument::new(vec![MathExpression::Fraction(
                MathFraction::new(text("S"), text("T")),
            )]);
            let nested_operand_width = layout_argument(
                &nested_operand,
                &mut fm,
                Some("F-X235 math"),
                MathLayoutStyle::new(size, true),
                Color::BLACK,
                "fx247-nested-operand",
                &mut Vec::new(),
            )
            .unwrap()
            .width;
            let nested_fraction = layout_fraction(
                &MathFraction::new(text("S"), nested_operand),
                &mut fm,
                Some("F-X235 math"),
                MathLayoutStyle::new(size, true),
                Color::BLACK,
                "fx247-nested-clearance",
                &mut Vec::new(),
            )
            .unwrap();
            assert!(
                (nested_fraction.width
                    - numerator_width.max(nested_operand_width)
                    - 2.0 * size * 2.0 / 18.0)
                    .abs()
                    < 1e-8
            );
            let PositionedElement::Line { start, width, .. } = &fraction.group.children[2] else {
                panic!("rule");
            };
            assert!((fraction.ascent - start.y - axis_units * size / units).abs() < 1e-8);
            let mut properties = MathProperties::new();
            properties.math_font = Some("F-X235 math".into());
            properties.pre_spacing = Some(0);
            let radical = OfficeMath::display(vec![CT_OMath::new(vec![MathExpression::Radical(
                MathRadical::new(text("T")),
            )])]);
            let (display, _) = layout_officemath(
                &radical,
                &mut fm,
                size,
                Color::BLACK,
                200.0,
                Some(&properties),
                "radical-frame",
                &mut Vec::new(),
            )
            .unwrap();
            let actual = ink_bounds(&display, &fm);
            assert!((actual.y - (100.0 + 75.0) * size / units).abs() < 1e-8);
            // A run-only display retains the ordinary frame, even when its
            // glyph ink would otherwise produce a negative leading shift.
            for expressions in [
                vec![],
                vec![MathRun::new("x").into()],
                vec![MathRun::new("x").into(), MathRun::new("\u{2004}").into(), {
                    let mut run = MathRun::new("text ");
                    run.properties.normal = Some(true);
                    run.into()
                }],
            ] {
                let argument = layout_expressions(
                    &expressions,
                    &mut fm,
                    Some("F-X235 math"),
                    MathLayoutStyle::new(size, true),
                    Color::BLACK,
                    0.0,
                    "fx247-short-base",
                    &mut Vec::new(),
                )
                .unwrap();
                let short = OfficeMath::display(vec![CT_OMath::new(expressions)]);
                let (display, _) = layout_officemath(
                    &short,
                    &mut fm,
                    size,
                    Color::BLACK,
                    200.0,
                    Some(&properties),
                    "fx247-short-display",
                    &mut Vec::new(),
                )
                .unwrap();
                if argument.width > 0.0 {
                    assert!(ink_bounds(&display, &fm).y >= ink_bounds(&argument, &fm).y - 1e-8);
                }
            }
            // Mixed/tall content keeps the actual-ink rule instead of inheriting
            // the short-frame lower bound.
            let mixed_expressions = vec![
                MathRun::new("x").into(),
                MathExpression::Fraction(MathFraction::new(text("S"), text("T"))),
            ];
            let mixed = OfficeMath::display(vec![CT_OMath::new(mixed_expressions)]);
            let (mixed, _) = layout_officemath(
                &mixed,
                &mut fm,
                size,
                Color::BLACK,
                200.0,
                Some(&properties),
                "fx247-mixed-display",
                &mut Vec::new(),
            )
            .unwrap();
            assert!((ink_bounds(&mixed, &fm).y - 100.0 * size / units).abs() < 1e-8);
            let root_context = MathLayoutStyle::new(size, true);
            let first = math_script_context(&mut fm, Some("F-X235 math"), root_context, 1).unwrap();
            let second = math_script_context(&mut fm, Some("F-X235 math"), first, 1).unwrap();
            let deep = math_script_context(&mut fm, Some("F-X235 math"), second, 1).unwrap();
            let degree =
                math_script_context(&mut fm, Some("F-X235 math"), root_context, 2).unwrap();
            assert!((first.font_size - size * 0.72).abs() < 1e-8);
            for style in [second, deep, degree] {
                assert!((style.font_size - size * 0.60).abs() < 1e-8);
                assert_eq!(style.script_level, 2);
            }
            let nested = MathExpression::Superscript(MathScript::new(
                text("x"),
                MathArgument::new(vec![MathExpression::Subscript(MathScript::new(
                    text("a"),
                    MathArgument::new(vec![MathExpression::Superscript(MathScript::new(
                        text("b"),
                        text("c"),
                    ))]),
                ))]),
            ));
            for (expression, expected) in [
                (
                    nested,
                    vec![("x", 1.0), ("a", 0.72), ("b", 0.60), ("c", 0.60)],
                ),
                (
                    MathExpression::Radical(MathRadical::with_degree(text("d"), text("x"))),
                    vec![("x", 1.0), ("d", 0.60)],
                ),
            ] {
                let measured = layout_expression(
                    &expression,
                    &mut fm,
                    Some("F-X235 math"),
                    root_context,
                    Color::BLACK,
                    "nested",
                    &mut Vec::new(),
                )
                .unwrap();
                let mut sizes = Vec::new();
                walk(&measured.group.children, &mut |element, _| {
                    if let PositionedElement::Text(run) = element {
                        sizes.push((run.text.clone(), run.font_size));
                    }
                });
                for (text, ratio) in expected {
                    let actual = sizes.iter().find(|(value, _)| value == text).unwrap().1;
                    assert!((actual - size * ratio).abs() < 1e-8, "{text}: {actual}");
                }
            }
            for (index, argument, above) in [(0, text("S"), true), (1, text("T"), false)] {
                let measured = layout_argument(
                    &argument,
                    &mut fm,
                    Some("F-X235 math"),
                    MathLayoutStyle::new(size, false),
                    Color::BLACK,
                    "ink",
                    &mut Vec::new(),
                )
                .unwrap();
                let ink = ink_bounds(&measured, &fm);
                let PositionedElement::Group(group) = &fraction.group.children[index] else {
                    panic!("argument");
                };
                if above {
                    assert!(group.transform.f + ink.y + ink.height < start.y - width / 2.0);
                } else {
                    assert!(group.transform.f + ink.y > start.y + width / 2.0);
                }
            }
        }
    }

    #[test]
    fn fx235_optical_script_alternates_use_one_subtable_per_lookup() {
        fn words(values: &[u16]) -> Vec<u8> {
            values.iter().flat_map(|v| v.to_be_bytes()).collect()
        }
        let base = oxml_layout::bundled_fonts::bundled_font_data();
        let face = ttf_parser::Face::parse(
            base.iter()
                .find(|(family, _)| *family == "Caladea")
                .unwrap()
                .1,
            0,
        )
        .unwrap();
        let a = face.glyph_index('a').unwrap().0;
        let b = face.glyph_index('b').unwrap().0;
        let c = face.glyph_index('c').unwrap().0;
        let mut gsub = words(&[1, 0, 10, 12, 26, 0, 1]);
        gsub.extend_from_slice(b"ssty");
        gsub.extend(words(&[8, 0, 1, 0, 1, 4, 3, 0, 2, 10, 30]));
        for (from, first, second) in [(a, b, c), (b, c, c)] {
            gsub.extend(words(&[1, 14, 1, 8, 2, first, second, 1, 1, from]));
        }
        let bytes = fx235_font_with_table(*b"GSUB", gsub);
        let face = ttf_parser::Face::parse(&bytes, 0).unwrap();
        for (level, expected) in [(0, a), (1, b), (2, c)] {
            let mut glyphs = [a];
            apply_script_alternates(&face, level, &mut glyphs);
            assert_eq!(glyphs, [expected]);
        }
    }

    #[test]
    fn fx235_upper_integral_limit_does_not_follow_lower_limit_width() {
        let mut fm = deterministic_font_manager();
        let mut upper_positions = Vec::new();
        for lower_text in ["a", "aaaaaaaaa"] {
            let mut nary = MathNary::new("∫", text("e"));
            nary.subscript = text(lower_text);
            nary.superscript = text("b");
            nary.hide_subscript = false;
            nary.hide_superscript = false;
            nary.limit_location = Some(LimitLocation::SubSuperscript);
            let measured = layout_nary(
                &nary,
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "fx235",
                &mut Vec::new(),
            )
            .unwrap();
            walk(&measured.group.children, &mut |element, transform| {
                if let PositionedElement::Text(run) = element
                    && run.text == "b"
                {
                    upper_positions.push(transform.apply(run.origin));
                }
            });
        }
        assert_eq!(upper_positions.len(), 2);
        assert!(
            (upper_positions[0].x - upper_positions[1].x).abs() < 1e-8,
            "upper attachment cannot depend on lower script width: {upper_positions:?}"
        );
    }

    #[test]
    fn fx235_fraction_rule_clears_both_ink_boxes() {
        let mut fm = deterministic_font_manager();
        for denominator in [
            text("T"),
            MathArgument::new(vec![MathExpression::Fraction(MathFraction::new(
                text("T"),
                text("C"),
            ))]),
        ] {
            let mut diagnostics = Vec::new();
            let fraction = layout_fraction(
                &MathFraction::new(text("S"), denominator.clone()),
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "fx235",
                &mut diagnostics,
            )
            .unwrap();
            let numerator = layout_argument(
                &text("S"),
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "numerator",
                &mut diagnostics,
            )
            .unwrap();
            let denominator = layout_argument(
                &denominator,
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "denominator",
                &mut diagnostics,
            )
            .unwrap();
            let PositionedElement::Group(num) = &fraction.group.children[0] else {
                panic!("numerator group")
            };
            let PositionedElement::Group(den) = &fraction.group.children[1] else {
                panic!("denominator group")
            };
            let PositionedElement::Line { start, width, .. } = &fraction.group.children[2] else {
                panic!("fraction rule")
            };
            assert!(
                num.transform.f
                    + ink_bounds(&numerator, &fm).y
                    + ink_bounds(&numerator, &fm).height
                    < start.y - width / 2.0,
                "numerator ink must clear rule"
            );
            assert!(
                den.transform.f + ink_bounds(&denominator, &fm).y > start.y + width / 2.0,
                "denominator metric box starts at {}, rule at {}",
                den.transform.f,
                start.y
            );
            assert!(
                start.y < fraction.ascent,
                "rule belongs above surrounding baseline"
            );
            assert!((den.transform.f + denominator.height() - fraction.height()).abs() < 1e-8);
        }
    }

    #[test]
    fn supported_math_expressions_measure_and_lower_to_bounded_groups() {
        let mut fm = deterministic_font_manager();
        let mut diagnostics = Vec::new();
        for (index, expression) in supported_expressions().iter().enumerate() {
            let measured = layout_expression(
                expression,
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                &format!("test/{index}"),
                &mut diagnostics,
            )
            .expect("supported expression layout");
            assert!(measured.is_bounded(), "expression {index}: {measured:?}");
            assert!(measured.width > 0.0, "expression {index} has no width");
            assert!(measured.height() > 0.0, "expression {index} has no height");
            assert!(!measured.group.children.is_empty(), "expression {index}");
        }
    }

    #[test]
    fn nested_and_scripted_fractions_keep_rules_clear_at_different_sizes() {
        let mut fm = deterministic_font_manager();
        let mut diagnostics = Vec::new();
        let nested = MathArgument::new(vec![MathExpression::Fraction(MathFraction::new(
            text("3"),
            text("10"),
        ))]);
        let script = MathArgument::new(vec![MathExpression::SubSuperscript(
            MathSubSuperscript::new(text("x"), text("i"), text("2")),
        )]);
        for size in [6.0, 11.0, 24.0, 48.0] {
            for (num, den) in [
                (text("3"), text("10")),
                (text("a+b"), text("c")),
                (nested.clone(), script.clone()),
                (script.clone(), nested.clone()),
                (nested.clone(), nested.clone()),
                (
                    MathArgument::new(vec![MathExpression::BorderBox(MathBorderBox::new(text(
                        "  ",
                    )))]),
                    text("15"),
                ),
                (
                    text("15"),
                    MathArgument::new(vec![MathExpression::BorderBox(MathBorderBox::new(text(
                        " ",
                    )))]),
                ),
            ] {
                let numerator = layout_argument(
                    &num,
                    &mut fm,
                    None,
                    MathLayoutStyle::new(size, false),
                    Color::BLACK,
                    "test",
                    &mut diagnostics,
                )
                .unwrap();
                let denominator = layout_argument(
                    &den,
                    &mut fm,
                    None,
                    MathLayoutStyle::new(size, false),
                    Color::BLACK,
                    "test",
                    &mut diagnostics,
                )
                .unwrap();
                for fraction_type in [FractionType::Bar, FractionType::NoBar] {
                    let mut fraction = MathFraction::new(num.clone(), den.clone());
                    fraction.fraction_type = fraction_type;
                    let measured = layout_fraction(
                        &fraction,
                        &mut fm,
                        None,
                        MathLayoutStyle::new(size, false),
                        Color::BLACK,
                        "test",
                        &mut diagnostics,
                    )
                    .unwrap();
                    let PositionedElement::Group(num_group) = &measured.group.children[0] else {
                        panic!("numerator group");
                    };
                    let PositionedElement::Group(den_group) = &measured.group.children[1] else {
                        panic!("denominator group");
                    };
                    let numerator_bottom = num_group.transform.f + numerator.height();
                    let denominator_top = den_group.transform.f;
                    assert!(numerator_bottom < denominator_top);
                    assert!(
                        (denominator_top + denominator.height() - measured.height()).abs() < 1e-8
                    );
                    assert!(
                        (num_group.transform.e + numerator.width / 2.0 - measured.width / 2.0)
                            .abs()
                            < 1e-8
                    );
                    assert!(
                        (den_group.transform.e + denominator.width / 2.0 - measured.width / 2.0)
                            .abs()
                            < 1e-8
                    );
                    if fraction_type == FractionType::NoBar {
                        assert_eq!(measured.group.children.len(), 2);
                        continue;
                    }
                    let PositionedElement::Line {
                        start, end, width, ..
                    } = &measured.group.children[2]
                    else {
                        panic!("fraction rule");
                    };
                    assert!(
                        start.y - width / 2.0 > numerator_bottom,
                        "rule intersects numerator at {size}pt"
                    );
                    assert!(
                        start.y + width / 2.0 < denominator_top,
                        "rule intersects denominator at {size}pt"
                    );
                    assert_eq!(start.y, end.y);
                    assert!(start.x >= 0.0 && end.x <= measured.width && end.x > start.x);
                }
            }
        }
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn vector_accents_have_visible_heads_without_missing_font_glyphs() {
        let mut fm = deterministic_font_manager();
        for character in ["⃗", "⃖", "⃡", "→", "←", "↔"] {
            let mut diagnostics = Vec::new();
            let measured = layout_accent(
                &MathAccent::new(character, text("AB")),
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "test",
                &mut diagnostics,
            )
            .unwrap();
            assert!(diagnostics.is_empty());
            assert!(measured.is_bounded());
            let lines = measured
                .group
                .children
                .iter()
                .filter(|child| matches!(child, PositionedElement::Line { .. }))
                .count();
            assert_eq!(
                lines,
                if matches!(character, "⃡" | "↔") {
                    5
                } else {
                    3
                }
            );
            let PositionedElement::Group(base) = measured.group.children.last().unwrap() else {
                panic!("accent base");
            };
            for child in &measured.group.children[..lines] {
                let PositionedElement::Line {
                    start, end, width, ..
                } = child
                else {
                    unreachable!()
                };
                assert!(start.y.max(end.y) + width / 2.0 < base.transform.f);
            }
        }
    }

    #[test]
    fn combining_macron_and_underbar_accents_span_their_complete_base() {
        let mut fm = deterministic_font_manager();
        for character in ["¯", "‾", "̄", "̅", "̲"] {
            let measured = layout_accent(
                &MathAccent::new(character, text("x+y")),
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "test",
                &mut Vec::new(),
            )
            .unwrap();
            let rule = measured
                .group
                .children
                .iter()
                .find_map(|child| match child {
                    PositionedElement::Line {
                        start, end, width, ..
                    } => Some((start, end, width)),
                    _ => None,
                })
                .expect("accent must be a full-width rule, not a combining glyph");
            assert_eq!(rule.0.x, 0.0);
            assert_eq!(rule.1.x, measured.width);
            let base = measured
                .group
                .children
                .iter()
                .find_map(|child| match child {
                    PositionedElement::Group(base) => Some(base),
                    _ => None,
                })
                .unwrap();
            if character == "̲" {
                assert!(rule.0.y - rule.2 / 2.0 > measured.ascent);
            } else {
                assert!(rule.0.y + rule.2 / 2.0 < base.transform.f);
            }
        }
    }

    #[test]
    fn growing_delimiters_center_on_and_enclose_tall_fraction_matrices() {
        let mut fm = deterministic_font_manager();
        for count in [2, 6] {
            let fraction = MathArgument::new(vec![MathExpression::Fraction(MathFraction::new(
                text("3"),
                text("10"),
            ))]);
            let matrix = MathArgument::new(vec![MathExpression::Matrix(MathMatrix::new(
                (0..count)
                    .map(|_| MathMatrixRow::new(vec![fraction.clone()]))
                    .collect(),
            ))]);
            let contents = layout_argument(
                &matrix,
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "test",
                &mut Vec::new(),
            )
            .unwrap();
            let measured = layout_delimiter(
                &MathDelimiter::new("(", ")", vec![matrix]),
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "test",
                &mut Vec::new(),
            )
            .unwrap();
            assert!((measured.height() - contents.height() * 1.08).abs() < 1e-8);
            let PositionedElement::Group(body) = &measured.group.children[1] else {
                panic!("matrix group");
            };
            let margin = (measured.height() - contents.height()) / 2.0;
            assert!(
                (body.transform.f - margin).abs() < 1e-8,
                "matrix must be vertically centered inside its fences"
            );
            assert!(margin > 0.0);
        }
    }

    /// Every glyph run in a measured group, depth first.
    fn glyph_runs(group: &GroupElement) -> Vec<GlyphRun> {
        let mut out = Vec::new();
        for child in &group.children {
            match child {
                PositionedElement::Text(run) => out.push(run.clone()),
                PositionedElement::Group(inner) => out.extend(glyph_runs(inner)),
                _ => {}
            }
        }
        out
    }

    fn layout_plain_run(fm: &mut FontManager, source: &str) -> MeasuredMath {
        let mut diagnostics = Vec::new();
        layout_argument(
            &text(source),
            fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "test",
            &mut diagnostics,
        )
        .expect("run layout")
    }

    #[test]
    fn math_runs_slant_letters_only_space_operators_and_keep_digits_in_the_math_font() {
        let mut fm = deterministic_font_manager();

        // `2x+1`: only `x` is italic; `+` is a binary operator with a medium space each side.
        let runs = glyph_runs(&layout_plain_run(&mut fm, "2x+1").group);
        let slanted: Vec<(&str, bool)> = runs.iter().map(|r| (r.text.as_str(), r.italic)).collect();
        assert_eq!(
            slanted,
            vec![("2", false), ("x", true), ("+", false), ("1", false)]
        );
        let tight = layout_plain_run(&mut fm, "2x").width
            + layout_plain_run(&mut fm, "1").width
            + glyph_runs(&layout_plain_run(&mut fm, "+").group)[0]
                .advances
                .iter()
                .sum::<f64>()
                * MATH_TEXT_X_SCALE;
        let spaced = layout_plain_run(&mut fm, "2x+1").width;
        assert!(
            (spaced - tight - 2.0 * 11.0 * BINARY_OPERATOR_GAP_EM).abs() < 0.05,
            "binary operator gap: {spaced} vs {tight}"
        );

        // A leading minus is unary and gets no space; a decimal comma is not punctuation.
        let unary = layout_plain_run(&mut fm, "-3").width;
        let bare = layout_plain_run(&mut fm, "3").width
            + glyph_runs(&layout_plain_run(&mut fm, "-").group)[0]
                .advances
                .iter()
                .sum::<f64>()
                * MATH_TEXT_X_SCALE;
        assert!(
            (unary - bare).abs() < 0.05,
            "unary minus: {unary} vs {bare}"
        );
        let decimal = glyph_runs(&layout_plain_run(&mut fm, "12,01").group);
        assert_eq!(
            decimal.len(),
            1,
            "decimal number stays one run: {decimal:?}"
        );

        // A symbol the math font lacks falls back on its own; the digits keep the math font.
        let mixed = glyph_runs(&layout_plain_run(&mut fm, "267⋅35").group);
        let digits: Vec<&GlyphRun> = mixed.iter().filter(|r| r.text != "⋅").collect();
        assert_eq!(digits.len(), 2);
        assert_eq!(digits[0].font_id, digits[1].font_id);
        assert!(
            digits.iter().all(|r| !r.glyph_ids.contains(&0)),
            "digits have glyphs"
        );

        // Typographic spaces are fixed gaps, never .notdef glyphs.
        let thin = layout_plain_run(&mut fm, "80\u{2009}000");
        assert!(
            glyph_runs(&thin.group)
                .iter()
                .all(|r| !r.text.contains('\u{2009}'))
        );
        let expected = layout_plain_run(&mut fm, "80").width
            + layout_plain_run(&mut fm, "000").width
            + 11.0 / 6.0;
        assert!(
            (thin.width - expected).abs() < 0.05,
            "thin space: {} vs {expected}",
            thin.width
        );
    }

    /// A run with OfficeMath run properties (`m:sty`, `m:nor`).
    fn styled_run(value: &str, style: Option<MathStyle>, normal: bool) -> MathExpression {
        let mut run = MathRun::new(value);
        run.properties.style = style;
        run.properties.normal = normal.then_some(true);
        run.into()
    }

    /// Inter-atom space of a laid-out list in mu: the list width minus the
    /// widths of its atoms laid out on their own.
    fn atom_space_mu(
        expressions: &[MathExpression],
        context: MathLayoutStyle,
        spacing: f64,
    ) -> f64 {
        let mut fm = deterministic_font_manager();
        let mut diagnostics = Vec::new();
        let list = layout_expressions(
            expressions,
            &mut fm,
            None,
            context,
            Color::BLACK,
            spacing,
            "test",
            &mut diagnostics,
        )
        .expect("list layout");
        let mut bare = 0.0;
        for expression in expressions {
            let parts: Vec<MathExpression> = match expression {
                MathExpression::Run(run) => run_atoms(run)
                    .into_iter()
                    .map(|(text, _)| {
                        let mut part = run.clone();
                        part.text = text;
                        part.into()
                    })
                    .collect(),
                other => vec![other.clone()],
            };
            for part in parts {
                // One atom alone has no neighbour to space against.
                bare += layout_expression(
                    &part,
                    &mut fm,
                    None,
                    context,
                    Color::BLACK,
                    "test",
                    &mut diagnostics,
                )
                .expect("atom layout")
                .width;
            }
        }
        (list.width - bare) * 18.0 / context.font_size
    }

    fn run_space_mu(value: &str) -> f64 {
        atom_space_mu(
            &[MathRun::new(value).into()],
            MathLayoutStyle::new(11.0, false),
            0.0,
        )
    }

    #[test]
    fn binary_operators_without_two_operands_are_ordinary_like_tex() {
        // (formula, total inter-atom space in mu): thin 3, medium 4, thick 5.
        for (formula, expected) in [
            ("−3", 0.0),       // leading minus
            ("(−3;2]", 3.0),   // after an opening bracket; thin after `;`
            ("(−∞;−4⟩", 3.0),  // after `(` and after `;`
            ("/:(−3)", 10.0),  // `:` is a relation; `(` then unary minus
            ("−3<x", 10.0),    // thick around `<` only
            ("a−b", 8.0),      // a real binary minus
            ("5−3x≥17", 18.0), // medium around `−`, thick around `≥`
            ("f(−x)", 0.0),    // unary inside brackets
            ("x=−3", 10.0),    // after a relation
            ("x,−3", 3.0),     // after a comma
            ("x;−3", 3.0),     // after a semicolon
            ("(x−)", 0.0),     // before a closing bracket
            ("x−=y", 10.0),    // before a relation
            ("x+−y", 8.0),     // after another binary operator
            ("12,01", 0.0),    // a decimal comma in one number
        ] {
            let actual = run_space_mu(formula);
            assert!(
                (actual - expected).abs() < 0.01,
                "{formula}: {actual} mu, expected {expected} mu"
            );
        }
    }

    #[test]
    fn atom_spacing_crosses_run_boundaries_without_extra_gaps() {
        let size = 11.0;
        let top = MathLayoutStyle::new(size, false);
        // `\{x \in \mathbb{R}; -3 < x\}` as MathML import splits it.
        let set = [
            MathRun::new("{x").into(),
            styled_run("∈", Some(MathStyle::Plain), false),
            styled_run("ℝ", None, true),
            MathRun::new(";−3<x}").into(),
        ];
        let actual = atom_space_mu(&set, top, size * EQUATION_SPACING_EM);
        assert!((actual - 23.0).abs() < 0.01, "set builder: {actual} mu");

        // `(-\infty; -4\rangle`: an upright `∞` run is an ordinary atom with
        // no gap before `;`.
        let interval = [
            MathRun::new("(−").into(),
            styled_run("∞", Some(MathStyle::Plain), false),
            MathRun::new(";−4⟩").into(),
        ];
        let actual = atom_space_mu(&interval, top, size * EQUATION_SPACING_EM);
        assert!((actual - 3.0).abs() < 0.01, "interval: {actual} mu");

        // `[-1, 1]`: the list comma is its own run and keeps its thin space.
        let list = [
            MathRun::new("[−1").into(),
            MathRun::new(",").into(),
            MathRun::new("1]").into(),
        ];
        let actual = atom_space_mu(&list, top, size * EQUATION_SPACING_EM);
        assert!((actual - 3.0).abs() < 0.01, "list: {actual} mu");

        // `\sin x`: an upright function name is an operator (thin space).
        let function = [styled_run("sin", None, true), MathRun::new("x").into()];
        let actual = atom_space_mu(&function, top, 0.0);
        assert!((actual - 3.0).abs() < 0.01, "function: {actual} mu");

        // `\text{a-b}` is one ordinary atom.
        let text_run = [styled_run("a-b", Some(MathStyle::Plain), true)];
        assert!(atom_space_mu(&text_run, top, 0.0).abs() < 0.01);

        // `f` followed by a bracket structure spaces like `f(`.
        let call = [
            MathRun::new("f").into(),
            MathExpression::Delimiter(MathDelimiter::new("(", ")", vec![text("x")])),
        ];
        assert!(atom_space_mu(&call, top, 0.0).abs() < 0.01);
    }

    #[test]
    fn script_styles_drop_conditional_spaces() {
        let script = MathLayoutStyle::new(11.0, false).script(SCRIPT_SCALE);
        // `x^{-1}` and `x^{a+b}`: no medium or thick space in a script.
        for formula in ["−1", "a+b", "n=1"] {
            let actual = atom_space_mu(&[MathRun::new(formula).into()], script, 0.0);
            assert!(actual.abs() < 0.01, "{formula} in a script: {actual} mu");
        }
        // The thin space after an operator survives every style.
        let function = [styled_run("sin", None, true), MathRun::new("x").into()];
        let actual = atom_space_mu(&function, script, 0.0);
        assert!(
            (actual - 3.0).abs() < 0.01,
            "function in a script: {actual} mu"
        );

        // A whole superscript: the base and the unary exponent are untouched.
        let mut fm = deterministic_font_manager();
        let mut diagnostics = Vec::new();
        let mut width = |exponent: &str| {
            layout_expression(
                &MathExpression::Superscript(MathScript::new(text("x"), text(exponent))),
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "test",
                &mut diagnostics,
            )
            .expect("script layout")
            .width
        };
        let negative = width("−1");
        let positive = width("1");
        let minus = {
            let mut fm = deterministic_font_manager();
            layout_expression(
                &MathRun::new("−").into(),
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false).script(SCRIPT_SCALE),
                Color::BLACK,
                "test",
                &mut Vec::new(),
            )
            .expect("minus")
            .width
        };
        assert!(
            (negative - positive - minus).abs() < 0.05,
            "x^(-1) adds only the minus glyph: {negative} vs {positive} + {minus}"
        );
    }

    #[test]
    fn structures_keep_their_calibrated_gap_and_take_atom_classes() {
        let size = 11.0;
        let top = MathLayoutStyle::new(size, false);
        let gap_mu = EQUATION_SPACING_EM * 18.0;
        // `x^2+1`: medium space on both sides of `+`, plus the structure gap.
        let sum = [
            MathExpression::Superscript(MathScript::new(text("x"), text("2"))),
            MathRun::new("+1").into(),
        ];
        let actual = atom_space_mu(&sum, top, size * EQUATION_SPACING_EM);
        assert!((actual - (8.0 + gap_mu)).abs() < 0.01, "x²+1: {actual} mu");
        // `-\frac{1}{2}`: unary minus before a fraction.
        let negative = [
            MathRun::new("−").into(),
            MathExpression::Fraction(MathFraction::new(text("1"), text("2"))),
        ];
        let actual = atom_space_mu(&negative, top, size * EQUATION_SPACING_EM);
        assert!((actual - gap_mu).abs() < 0.01, "−½: {actual} mu");
        // `\lim_{x} = 1`: a scripted operator keeps its class (Op–Rel thick).
        let mut lim = MathRun::new("lim");
        lim.properties.normal = Some(true);
        let limit = [
            MathExpression::Subscript(MathScript::new(
                MathArgument::new(vec![lim.into()]),
                text("x"),
            )),
            MathRun::new("=1").into(),
        ];
        let actual = atom_space_mu(&limit, top, 0.0);
        assert!((actual - 10.0).abs() < 0.01, "lim = 1: {actual} mu");
    }

    #[test]
    fn operator_after_a_script_is_binary_and_bars_extend_over_their_base() {
        let mut fm = deterministic_font_manager();
        let mut diagnostics = Vec::new();
        let script = MathExpression::Superscript(MathScript::new(text("x"), text("2")));
        let with_plus = layout_argument(
            &MathArgument::new(vec![
                script.clone(),
                MathExpression::Run(MathRun::new("+1")),
            ]),
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "test",
            &mut diagnostics,
        )
        .expect("layout");
        let alone = layout_argument(
            &MathArgument::new(vec![script]),
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "test",
            &mut diagnostics,
        )
        .expect("layout");
        let plus_one = layout_plain_run(&mut fm, "+1").width; // leading `+` alone is unary
        assert!(
            with_plus.width - alone.width - plus_one > 11.0 * BINARY_OPERATOR_GAP_EM * 1.5,
            "`+` after x² is binary: {} vs {} + {plus_one}",
            with_plus.width,
            alone.width
        );

        let base = layout_plain_run(&mut fm, "AB");
        let under = layout_expression(
            &MathExpression::Bar(MathBar::new(BarPosition::Bottom, text("AB"))),
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "test",
            &mut diagnostics,
        )
        .expect("bar layout");
        assert!((under.width - base.width).abs() < 1e-6);
        assert!(under.descent > base.descent, "underbar adds descent");
        assert!(
            (under.ascent - base.ascent).abs() < 1e-6,
            "underbar leaves ascent alone"
        );
        let over = layout_expression(
            &MathExpression::Bar(MathBar::new(BarPosition::Top, text("AB"))),
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "test",
            &mut diagnostics,
        )
        .expect("bar layout");
        assert!(over.ascent > base.ascent, "overbar adds ascent");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn equation_descent_does_not_move_the_surrounding_text_baseline() {
        let mut fm = deterministic_font_manager();
        let mut diagnostics = Vec::new();
        let ordinary = layout_text(
            "before",
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            false,
            false,
            "text",
            &mut diagnostics,
        )
        .expect("text layout");
        let subscript = layout_expression(
            &MathExpression::Subscript(MathScript::new(text("x"), text("deep"))),
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "equation",
            &mut diagnostics,
        )
        .expect("subscript layout");
        assert!(subscript.descent > ordinary.descent);
        let lines = break_into_lines(
            &[
                InlineItem::Text(oxml_layout::TextSegment {
                    text: "before".to_owned(),
                    direction: oxml_layout::TextDirection::Auto,
                    source: None,
                    font_id: match &ordinary.group.children[0] {
                        PositionedElement::Text(run) => run.font_id,
                        _ => panic!("text glyph run"),
                    },
                    font_size: 11.0,
                    glyph_ids: vec![1],
                    advances: vec![ordinary.width],
                    width: ordinary.width,
                    ascent: ordinary.ascent,
                    descent: ordinary.descent,
                    line_gap: 0.0,
                    color: Color::BLACK,
                    bold: false,
                    italic: false,
                    underline: None,
                    strike: false,
                    dstrike: false,
                    highlight: None,
                    baseline_offset: 0.0,
                    hyperlink_url: None,
                    field_kind: None,
                    field_source: None,
                    note: None,
                    note_reference_source: None,
                }),
                InlineItem::Group {
                    width: subscript.width,
                    height: subscript.height(),
                    baseline: Some(subscript.ascent),
                    group: subscript.group,
                },
            ],
            &LineBreakParams {
                available_width: 300.0,
                ..Default::default()
            },
            &fm,
        )
        .expect("line layout");
        assert!((lines[0].ascent - ordinary.ascent.max(subscript.ascent)).abs() < 1.0e-9);
        assert!((lines[0].descent - subscript.descent).abs() < 1.0e-9);
        let LineItem::Text(adjacent) = &lines[0].items[0] else {
            panic!("adjacent text");
        };
        assert_eq!(adjacent.baseline_offset, 0.0);
    }

    #[test]
    fn unsupported_math_content_is_diagnostic_and_remains_preserved() {
        let namespace = rdocx_oxml::namespace::M_NS;
        let source = format!(
            r#"<m:oMath xmlns:m="{namespace}" xmlns:x="urn:producer"><m:r><m:t>x</m:t></m:r><x:visible data="kept">raw</x:visible></m:oMath>"#
        );
        let equation = CT_OMath::from_xml(source.as_bytes()).expect("math parses");
        let original = equation.to_xml().expect("math saves");
        let mut fm = deterministic_font_manager();
        let mut diagnostics = Vec::new();
        let (measured, display) = layout_officemath(
            &OfficeMath::Inline(equation.clone()),
            &mut fm,
            11.0,
            Color::BLACK,
            300.0,
            None,
            "paragraph/run-boundary/0/raw-child/0",
            &mut diagnostics,
        )
        .expect("math layout");
        assert!(!display);
        assert!(measured.width > 0.0);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].message,
            "OfficeMath content at paragraph/run-boundary/0/raw-child/0 was preserved but could not be rendered"
        );
        assert_eq!(equation.to_xml().expect("math resaves"), original);
        assert!(
            std::str::from_utf8(&original)
                .expect("UTF-8 XML")
                .contains(r#"<x:visible data="kept">raw</x:visible>"#)
        );
    }

    #[test]
    fn nary_side_limits_share_a_column_next_to_the_operator() {
        let mut fm = deterministic_font_manager();
        for operator in ["∑", "∏", "∫"] {
            let mut nary = MathNary::new(operator, text("x"));
            nary.hide_subscript = false;
            nary.hide_superscript = false;
            nary.subscript = text("i=1");
            nary.superscript = text("n");
            nary.limit_location = Some(LimitLocation::SubSuperscript);
            let measured = layout_nary(
                &nary,
                &mut fm,
                None,
                MathLayoutStyle::new(11.0, false),
                Color::BLACK,
                "test",
                &mut Vec::new(),
            )
            .unwrap();
            let PositionedElement::Group(decorated) = &measured.group.children[0] else {
                panic!("operator group");
            };
            let PositionedElement::Group(upper) = &decorated.children[1] else {
                panic!("upper limit");
            };
            let PositionedElement::Group(lower) = &decorated.children[2] else {
                panic!("lower limit");
            };
            assert!((upper.transform.e - lower.transform.e).abs() < 1e-9);
            assert!(upper.transform.f < lower.transform.f);
        }
    }

    #[test]
    fn document_math_properties_control_display_geometry_font_and_nary_limits() {
        let mut nary = MathNary::new("∑", text("x"));
        nary.hide_subscript = false;
        nary.hide_superscript = false;
        nary.subscript = text("i=0");
        nary.superscript = text("n");
        let equation = OfficeMath::display(vec![CT_OMath::new(vec![MathExpression::Nary(nary)])]);
        let mut properties = MathProperties::new();
        properties.math_font = Some("Caladea".to_owned());
        properties.justification = Some(MathJustification::Right);
        properties.left_margin = Some(200);
        properties.right_margin = Some(400);
        properties.pre_spacing = Some(80);
        properties.post_spacing = Some(120);
        properties.intra_spacing = Some(60);
        properties.nary_limit_location = Some(LimitLocation::UnderOver);

        let mut fm = deterministic_font_manager();
        let (measured, display) = layout_officemath(
            &equation,
            &mut fm,
            11.0,
            Color::BLACK,
            300.0,
            Some(&properties),
            "display",
            &mut Vec::new(),
        )
        .expect("configured display layout");
        assert!(display);
        assert_eq!(measured.width, 300.0);
        assert!(measured.ascent > 27.0);
        assert!(measured.descent > 18.0);
        let PositionedElement::Group(content) = &measured.group.children[0] else {
            panic!("display content group");
        };
        assert!(content.transform.e > 10.0);
        assert_eq!(content.transform.f, 4.0);
        let expected_font = fm
            .resolve_font_for_text(Some("Caladea"), false, false, "∑")
            .expect("Caladea font");
        let mut actual_fonts = Vec::new();
        walk(&measured.group.children, &mut |element, _| {
            if let PositionedElement::Text(run) = element {
                actual_fonts.push(run.font_id);
            }
        });
        assert!(actual_fonts.contains(&expected_font));
    }

    #[test]
    fn matrix_baselines_and_delimiter_growth_follow_typed_properties() {
        let rows = vec![
            MathMatrixRow::new(vec![text("top")]),
            MathMatrixRow::new(vec![text("bottom")]),
        ];
        let mut top = MathMatrix::new(rows.clone());
        top.properties.base_justification = Some(MatrixBaseJustification::Top);
        let mut bottom = MathMatrix::new(rows);
        bottom.properties.base_justification = Some(MatrixBaseJustification::Bottom);
        let mut fm = deterministic_font_manager();
        let top = layout_matrix(
            &top,
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "matrix/top",
            &mut Vec::new(),
        )
        .expect("top matrix");
        let bottom = layout_matrix(
            &bottom,
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "matrix/bottom",
            &mut Vec::new(),
        )
        .expect("bottom matrix");
        assert!(top.ascent < bottom.ascent);
        assert!(top.descent > bottom.descent);
        assert_eq!(top.height(), bottom.height());

        let fraction = MathArgument::new(vec![MathExpression::Fraction(MathFraction::new(
            text("1"),
            text("2"),
        ))]);
        let mut fixed = MathDelimiter::new("(", ")", vec![fraction.clone()]);
        fixed.grow = Some(false);
        let mut growing = MathDelimiter::new("(", ")", vec![fraction]);
        growing.grow = Some(true);
        let fixed = layout_delimiter(
            &fixed,
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "delimiter/fixed",
            &mut Vec::new(),
        )
        .expect("fixed delimiter");
        let growing = layout_delimiter(
            &growing,
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            "delimiter/growing",
            &mut Vec::new(),
        )
        .expect("growing delimiter");
        let delimiter_scale = |value: &MeasuredMath| {
            let PositionedElement::Group(delimiter) = &value.group.children[0] else {
                panic!("delimiter group");
            };
            delimiter.transform.d
        };
        assert_eq!(delimiter_scale(&fixed), 1.0);
        assert!(delimiter_scale(&growing) > 1.0);
    }

    #[test]
    #[ignore = "requires the authenticated caller Cambria collection"]
    fn fx247_physical_math_atom_correction_is_not_reapplied_at_scripts() {
        let path =
            std::env::var("RDOCX_FX247_NATIVE_FONT").expect("authenticated caller font path");
        let mut fm =
            FontManager::new_with_fonts(vec![("Cambria".to_owned(), std::fs::read(path).unwrap())]);
        let context = MathLayoutStyle::new(12.0, false);
        let family = Some("Cambria Math");
        for (logical, mapped) in [("x", '𝑥'), ("f", '𝑓'), ("α", '𝛼')] {
            let id = fm
                .resolve_font_for_text(family, false, false, &mapped.to_string())
                .unwrap();
            let data = fm.font_data(id).unwrap();
            let face = ttf_parser::Face::parse(&data.data, data.face_index).unwrap();
            let glyph = face.glyph_index(mapped).unwrap();
            let units = f64::from(face.units_per_em());
            let raw = f64::from(face.glyph_hor_advance(glyph).unwrap()) * context.font_size / units;
            let correction = f64::from(
                face.tables()
                    .math
                    .unwrap()
                    .glyph_info
                    .unwrap()
                    .italic_corrections
                    .unwrap()
                    .get(glyph)
                    .unwrap()
                    .value,
            ) * context.font_size
                / units;
            assert!(correction > 0.0, "meaningful positive correction {logical}");
            let base = layout_argument(
                &text(logical),
                &mut fm,
                family,
                context,
                Color::BLACK,
                "fx247-base",
                &mut Vec::new(),
            )
            .unwrap();
            assert!((base.width - raw - correction).abs() < 1e-8);
            let position = |value: &MeasuredMath, index: usize| {
                let PositionedElement::Group(group) = &value.group.children[index] else {
                    panic!("script group")
                };
                group.transform.e
            };
            for superscript in [false, true] {
                let expression = if superscript {
                    MathExpression::Superscript(MathScript::new(text(logical), text("2")))
                } else {
                    MathExpression::Subscript(MathScript::new(text(logical), text("2")))
                };
                let measured = layout_expression(
                    &expression,
                    &mut fm,
                    family,
                    context,
                    Color::BLACK,
                    "fx247-script",
                    &mut Vec::new(),
                )
                .unwrap();
                let expected = raw + if superscript { correction } else { 0.0 };
                assert!(
                    (position(&measured, 1) - expected).abs() < 1e-8,
                    "{logical} superscript={superscript}"
                );
            }
            let combined = layout_three_part_script(
                &text(logical),
                &text("2"),
                &text("3"),
                false,
                &mut fm,
                family,
                context,
                Color::BLACK,
                "fx247-combined",
                &mut Vec::new(),
            )
            .unwrap();
            assert!((position(&combined, 1) - raw - correction).abs() < 1e-8);
            assert!((position(&combined, 2) - raw).abs() < 1e-8);
        }
        // A multi-letter identifier pays only its final correction. Normal
        // text and the historical pi spelling do not enter this added advance.
        let mut normal = MathRun::new("f");
        normal.properties.normal = Some(true);
        let normal = layout_run(
            &normal,
            &mut fm,
            family,
            context,
            Color::BLACK,
            "normal",
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(normal.terminal_italic_advance, 0.0);
        let pi = layout_run(
            &MathRun::new("π"),
            &mut fm,
            family,
            context,
            Color::BLACK,
            "pi",
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(pi.terminal_italic_advance, 0.0);
        let mixed = layout_run(
            &MathRun::new("xf"),
            &mut fm,
            family,
            context,
            Color::BLACK,
            "identifier",
            &mut Vec::new(),
        )
        .unwrap();
        let id = fm
            .resolve_font_for_text(family, false, false, "𝑥𝑓")
            .unwrap();
        let data = fm.font_data(id).unwrap();
        let face = ttf_parser::Face::parse(&data.data, data.face_index).unwrap();
        let raw = ['𝑥', '𝑓']
            .iter()
            .map(|c| {
                f64::from(
                    face.glyph_hor_advance(face.glyph_index(*c).unwrap())
                        .unwrap(),
                ) * context.font_size
                    / f64::from(face.units_per_em())
            })
            .sum::<f64>();
        assert!((mixed.width - raw - mixed.terminal_italic_advance).abs() < 1e-8);
    }

    #[test]
    fn fx247_non_math_fraction_retains_fallback_padding() {
        let mut fm = FontManager::new_deterministic().unwrap();
        let size = 11.0;
        let context = MathLayoutStyle::new(size, true);
        let operand = layout_argument(
            &text("1"),
            &mut fm,
            None,
            context,
            Color::BLACK,
            "fallback-operand",
            &mut Vec::new(),
        )
        .unwrap();
        let fraction = layout_fraction(
            &MathFraction::new(text("1"), text("1")),
            &mut fm,
            None,
            context,
            Color::BLACK,
            "fallback-fraction",
            &mut Vec::new(),
        )
        .unwrap();
        assert!((fraction.width - operand.width - 2.0 * size * 0.06).abs() < 1e-8);
    }

    #[test]
    fn inline_and_display_equations_share_the_document_page_frame_and_pdf_backends() {
        let word = rdocx_oxml::namespace::W_NS;
        let math = rdocx_oxml::namespace::M_NS;
        let xml = format!(
            r#"<w:document xmlns:w="{word}" xmlns:m="{math}"><w:body><w:p><w:r><w:t>before</w:t></w:r><m:oMath><m:r><m:t>x</m:t></m:r></m:oMath><w:r><w:t>after</w:t></w:r></w:p><w:p><m:oMathPara><m:oMathParaPr><m:jc m:val="center"/></m:oMathParaPr><m:oMath><m:f><m:num><m:r><m:t>1</m:t></m:r></m:num><m:den><m:r><m:t>2</m:t></m:r></m:den></m:f></m:oMath></m:oMathPara></w:p><w:sectPr/></w:body></w:document>"#
        );
        let document = CT_Document::from_xml(xml.as_bytes()).expect("document parses");
        let result =
            crate::layout_document_deterministic(&layout_input(document)).expect("document layout");
        assert_eq!(result.pages.len(), 1);
        let mut tokens = Vec::new();
        walk(&result.pages[0].elements, &mut |element, _| {
            if let PositionedElement::Text(run) = element {
                tokens.push(run.text.clone());
            }
        });
        assert!(tokens.iter().any(|token| token == "before"));
        assert!(tokens.iter().any(|token| token == "x"));
        assert!(tokens.iter().any(|token| token == "after"));
        assert!(tokens.iter().any(|token| token == "1"));
        assert!(tokens.iter().any(|token| token == "2"));
        let token_position = |expected: &str| {
            tokens
                .iter()
                .position(|token| token == expected)
                .unwrap_or_else(|| panic!("missing {expected}"))
        };
        assert!(token_position("before") < token_position("x"));
        assert!(token_position("x") < token_position("after"));
        assert!(token_position("after") < token_position("1"));
        fn contains_group(element: &PositionedElement) -> bool {
            match element {
                PositionedElement::Group(_) => true,
                PositionedElement::MarkedContent { children, .. } => {
                    children.iter().any(contains_group)
                }
                _ => false,
            }
        }
        assert!(result.pages[0].elements.iter().any(contains_group));
    }

    #[test]
    fn officemath_baselines_and_glyph_geometry_match_the_pinned_word_pdf_oracle() {
        const TOLERANCE: f64 = 1.0;
        const EXPECTED: [(f64, f64, f64); 13] = [
            (5.43, 10.45, 2.44),
            (7.71, 19.24, 8.93),
            (8.39, 10.45, 3.69),
            (10.57, 12.04, 2.44),
            (10.57, 12.04, 3.69),
            (11.71, 12.04, 3.69),
            (13.88, 12.38, 2.81),
            (24.37, 16.90, 8.89),
            (16.18, 10.45, 8.28),
            (21.47, 16.28, 2.44),
            (21.62, 24.78, 14.77),
            (24.07, 11.29, 2.64),
            (5.43, 13.33, 5.68),
        ];
        let (combined, actual) = golden_geometry();
        assert!(
            geometry_matches((195.50, 24.78, 14.77), combined, TOLERANCE),
            "combined geometry {combined:?}"
        );
        assert_eq!(actual.len(), EXPECTED.len());
        for (index, (expected, actual)) in EXPECTED.into_iter().zip(actual).enumerate() {
            assert!(
                geometry_matches(expected, actual, TOLERANCE),
                "expression {index}: expected {expected:?}, got {actual:?}"
            );
        }

        let manifest = include_str!("../../../scripts/officemath_oracle_manifest.json");
        for binding in [
            r#""word_identity": "Microsoft Word 16.104 build 16.104.25121423""#,
            r#""poppler_identity": "pdftoppm version 26.01.0""#,
            r#""dpi": 150"#,
            r#""geometry_tolerance_pt": 1.0"#,
            r#""source_sha256": "961f6c30011e922d334487e6f94be5f0021e1586be21df2a03c3f4783b7a795f""#,
            r#""page_size_pt": [612.0, 792.0]"#,
            r#""word_pdf_math_bbox_pt": [208.25, 93.28, 403.44, 132.80]"#,
            r#""word_expression_glyph_indices""#,
            r#""rust_expression_glyph_indices""#,
            r#""raster_expression_windows_pt""#,
        ] {
            assert!(
                manifest.contains(binding),
                "missing oracle binding {binding}"
            );
        }
        assert!(!manifest.contains("word_normalized_geometry_pt"));
    }

    #[test]
    fn officemath_golden_rejects_baseline_delimiter_and_operator_mutations() {
        const TOLERANCE: f64 = 1.0;
        const PERTURBATION: f64 = 1.01;
        let (combined, mut expressions) = golden_geometry();
        let baseline_mutation = (combined.0, combined.1 + PERTURBATION, combined.2);
        assert!(!geometry_matches(combined, baseline_mutation, TOLERANCE));

        let delimiter = expressions[11];
        expressions[11].0 += PERTURBATION;
        assert!(!geometry_matches(delimiter, expressions[11], TOLERANCE));

        let operator = expressions[10];
        expressions[10].1 += PERTURBATION;
        assert!(!geometry_matches(operator, expressions[10], TOLERANCE));
    }

    fn golden_geometry() -> (Geometry, Vec<Geometry>) {
        let mut fm = deterministic_font_manager();
        let expressions = supported_expressions();
        let measured = layout_expressions(
            &expressions,
            &mut fm,
            None,
            MathLayoutStyle::new(11.0, false),
            Color::BLACK,
            11.0 * EQUATION_SPACING_EM,
            "golden",
            &mut Vec::new(),
        )
        .expect("golden layout");
        let parts = expressions
            .iter()
            .map(|expression| {
                let value = layout_expression(
                    expression,
                    &mut fm,
                    None,
                    MathLayoutStyle::new(11.0, false),
                    Color::BLACK,
                    "golden",
                    &mut Vec::new(),
                )
                .expect("expression layout");
                (value.width, value.ascent, value.descent)
            })
            .collect();
        ((measured.width, measured.ascent, measured.descent), parts)
    }

    fn geometry_matches(expected: Geometry, actual: Geometry, tolerance: f64) -> bool {
        (expected.0 - actual.0).abs() <= tolerance
            && (expected.1 - actual.1).abs() <= tolerance
            && (expected.2 - actual.2).abs() <= tolerance
    }

    #[test]
    fn empty_border_boxes_have_four_edges_and_writing_height() {
        let mut fm = deterministic_font_manager();
        for size in [6.0, 11.0, 24.0] {
            for base in [MathArgument::default(), text(" "), text("  "), text("10")] {
                let mut diagnostics = Vec::new();
                let measured = layout_border_box(
                    &MathBorderBox::new(base),
                    &mut fm,
                    None,
                    MathLayoutStyle::new(size, false),
                    Color::BLACK,
                    "test",
                    &mut diagnostics,
                )
                .unwrap();
                assert!(diagnostics.is_empty());
                assert!(measured.height() > size);
                assert!(measured.width > size * 0.5);
                let mut edges = 0;
                for child in &measured.group.children {
                    if let PositionedElement::Line {
                        start, end, width, ..
                    } = child
                    {
                        edges += 1;
                        for p in [start, end] {
                            assert!(p.x - width / 2.0 >= -1e-8);
                            assert!(p.y - width / 2.0 >= -1e-8);
                            assert!(p.x + width / 2.0 <= measured.width + 1e-8);
                            assert!(p.y + width / 2.0 <= measured.height() + 1e-8);
                        }
                    }
                }
                assert_eq!(edges, 4);
            }
        }
    }

    #[test]
    fn boxed_sub_and_superscripts_do_not_intersect() {
        let mut fm = deterministic_font_manager();
        for size in [6.0, 11.0, 24.0] {
            let base = layout_argument(
                &text("x"),
                &mut fm,
                None,
                MathLayoutStyle::new(size, false),
                Color::BLACK,
                "test",
                &mut Vec::new(),
            )
            .unwrap();
            let sub = layout_border_box(
                &MathBorderBox::new(text(" ")),
                &mut fm,
                None,
                MathLayoutStyle::new(size * SCRIPT_SCALE, false),
                Color::BLACK,
                "test",
                &mut Vec::new(),
            )
            .unwrap();
            let sup = layout_border_box(
                &MathBorderBox::new(text("2")),
                &mut fm,
                None,
                MathLayoutStyle::new(size * SCRIPT_SCALE, false),
                Color::BLACK,
                "test",
                &mut Vec::new(),
            )
            .unwrap();
            let sup_height = sup.height();
            let context = MathLayoutStyle::new(size, false);
            let shifts = script_shifts(&base, &sub, &sup, &mut fm, None, context).unwrap();
            let correction = italic_correction(&base, &fm);
            let measured =
                layout_measured_scripts(base, sub, sup, false, context, shifts, correction);
            let PositionedElement::Group(upper) = &measured.group.children[1] else {
                panic!("upper")
            };
            let PositionedElement::Group(lower) = &measured.group.children[2] else {
                panic!("lower")
            };
            assert!(upper.transform.f + sup_height < lower.transform.f);
        }
    }

    #[test]
    fn math_run_r_pr_font_size_and_color_control_pdf_layout() {
        let mut fm = FontManager::new();
        let mut small = OfficeMath::inline(vec![MathExpression::Superscript(MathScript::new(
            MathArgument::text("x"),
            MathArgument::text("2"),
        ))]);
        let mut large = small.clone();

        let small_rpr = rdocx_oxml::CT_RPr {
            font_ascii: Some("Cambria Math".to_owned()),
            font_hansi: Some("Cambria Math".to_owned()),
            font_cs: Some("Cambria Math".to_owned()),
            sz: Some(rdocx_oxml::HalfPoint::from_pt(10.0)),
            sz_cs: Some(rdocx_oxml::HalfPoint::from_pt(10.0)),
            color: Some("112233".to_owned()),
            ..rdocx_oxml::CT_RPr::default()
        };
        let large_rpr = rdocx_oxml::CT_RPr {
            sz: Some(rdocx_oxml::HalfPoint::from_pt(20.0)),
            sz_cs: Some(rdocx_oxml::HalfPoint::from_pt(20.0)),
            ..small_rpr.clone()
        };
        small.apply_run_properties(&small_rpr);
        large.apply_run_properties(&large_rpr);

        let mut diagnostics = Vec::new();
        let (small_measured, _) = layout_officemath(
            &small,
            &mut fm,
            11.0,
            Color::BLACK,
            400.0,
            None,
            "small",
            &mut diagnostics,
        )
        .unwrap();
        let (large_measured, _) = layout_officemath(
            &large,
            &mut fm,
            11.0,
            Color::BLACK,
            400.0,
            None,
            "large",
            &mut diagnostics,
        )
        .unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        // Large (20pt) should be roughly double the dimensions of small (10pt)
        let width_ratio = large_measured.width / small_measured.width;
        assert!(
            (1.8..=2.2).contains(&width_ratio),
            "expected ~2x width ratio, got {width_ratio} (small={}, large={})",
            small_measured.width,
            large_measured.width
        );

        let mut large_sizes = Vec::new();
        walk(&large_measured.group.children, &mut |element, _| {
            if let PositionedElement::Text(run) = element {
                large_sizes.push((run.text.clone(), run.font_size, run.color));
            }
        });
        assert!(large_sizes.len() >= 2, "{large_sizes:?}");
        let base_size = large_sizes[0].1;
        let sup_size = large_sizes[1].1;
        assert!((base_size - 20.0).abs() < 0.01, "base_size={base_size}");
        assert!(
            sup_size < base_size * 0.8,
            "superscript should scale down: base={base_size}, sup={sup_size}"
        );
        assert_eq!(large_sizes[0].2, Color::from_hex("112233"));
    }
}
