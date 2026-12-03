//! `{{name}}` substitution in node text.

/// Fill `{{name}}` from matching input labels and `{{#}}` from the loop index.
///
/// An unmatched placeholder is left untouched rather than blanked: blanking it
/// would silently change what the prompt asks for.
pub fn render_template(
    text: &str,
    inputs: &[(String, String)],
    loop_index: Option<usize>,
) -> String {
    let mut out = text.to_owned();
    if let Some(i) = loop_index {
        out = out.replace("{{#}}", &i.to_string());
    }
    for (label, value) in inputs {
        if label.is_empty() {
            continue;
        }
        out = out.replace(&format!("{{{{{label}}}}}"), value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    #[test]
    fn substitutes_a_named_placeholder() {
        let out = render_template("describe {{color}}", &inputs(&[("color", "red")]), None);
        assert_eq!(out, "describe red");
    }

    #[test]
    fn substitutes_the_loop_index() {
        assert_eq!(render_template("run {{#}}", &[], Some(2)), "run 2");
    }

    #[test]
    fn an_unmatched_placeholder_is_left_alone_rather_than_blanked() {
        assert_eq!(render_template("hi {{nobody}}", &[], None), "hi {{nobody}}");
    }

    #[test]
    fn an_unlabelled_input_substitutes_nothing() {
        let out = render_template("no placeholders here", &inputs(&[("", "value")]), None);
        assert_eq!(out, "no placeholders here");
    }
}
