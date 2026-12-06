use yew::prelude::*;

/// Keeps the value of a select element equal to `value` after its options change, so Yew's
/// reconciliation of asynchronously loaded options never leaves another option selected.
#[hook]
pub fn use_select_value(value: String, options: usize) -> NodeRef {
    let node = use_node_ref();
    {
        let node = node.clone();
        use_effect_with((value, options), move |(val, _)| {
            if let Some(el) = node.cast::<web_sys::HtmlSelectElement>() {
                el.set_value(val);
            }
        });
    }
    node
}
