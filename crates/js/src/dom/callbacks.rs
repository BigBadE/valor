//! V8 glue: native `__valor_*` callbacks + installation.
//!
//! Each callback recovers the shared [`DomBindings`] from its `External` data,
//! coerces arguments, calls the corresponding DOM operation, and writes the
//! result back. The actual DOM logic lives on `DomBindings` (in the parent and
//! sibling modules); this file is only the V8 marshalling boundary.

use super::DomBindings;
use core::ffi::c_void;
use v8::{
    Context, ContextScope, External, Function, FunctionCallbackArguments, Global, Isolate, Local,
    PromiseResolver, ReturnValue, String as V8String,
};

/// Recover the `&DomBindings` an `External` callback-data pointer refers to.
fn bindings(args: &FunctionCallbackArguments) -> Option<&'static DomBindings> {
    let external = Local::<External>::try_from(args.data()).ok()?;
    let ptr = external.value();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the pointer was produced from a `&DomBindings` whose backing box is
    // owned by the `JsEngine` for at least as long as any callback can run.
    Some(unsafe { &*ptr.cast::<DomBindings>() })
}

/// Read callback argument `index` as a string ("" if missing/uncoercible).
fn arg_str(
    scope: &mut v8::PinScope<'_, '_>,
    args: &FunctionCallbackArguments,
    index: i32,
) -> String {
    args.get(index)
        .to_string(scope)
        .map_or_else(String::new, |value| value.to_rust_string_lossy(scope))
}

/// Read callback argument `index` as an i32 (-1 if missing/uncoercible).
fn arg_i32(scope: &mut v8::PinScope<'_, '_>, args: &FunctionCallbackArguments, index: i32) -> i32 {
    args.get(index).int32_value(scope).unwrap_or(-1)
}

/// Set a `ReturnValue` to a JS string (undefined if allocation fails).
fn set_string(scope: &mut v8::PinScope<'_, '_>, ret: &mut ReturnValue, text: &str) {
    if let Some(value) = V8String::new(scope, text) {
        ret.set(value.into());
    } else {
        ret.set_undefined();
    }
}

fn cb_get_element_by_id(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let id = arg_str(scope, &args, 0);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.get_element_by_id(&id)));
}

fn cb_query_selector(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let selector = arg_str(scope, &args, 0);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.query_selector(&selector)));
}

fn cb_query_selector_all(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let selector = arg_str(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.query_selector_all(&selector));
    set_string(scope, &mut ret, &result);
}

fn cb_set_style(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let css = arg_str(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.set_style(handle, &css);
    }
    ret.set_undefined();
}

fn cb_set_attr(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let name = arg_str(scope, &args, 1);
    let value = arg_str(scope, &args, 2);
    if let Some(dom) = bindings(&args) {
        dom.set_attr(handle, &name, &value);
    }
    ret.set_undefined();
}

fn cb_get_attr(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let name = arg_str(scope, &args, 1);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.get_attr(handle, &name));
    set_string(scope, &mut ret, &result);
}

fn cb_set_class(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let class_list = arg_str(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.set_class(handle, &class_list);
    }
    ret.set_undefined();
}

fn cb_get_class(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.get_class(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_tag_name(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.tag_name(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_get_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.get_text_content(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_set_text(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let text = arg_str(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.set_text_content(handle, &text);
    }
    ret.set_undefined();
}

fn cb_set_inner_html(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let html = arg_str(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.set_inner_html(handle, &html);
    }
    ret.set_undefined();
}

fn cb_ancestors(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.ancestors(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_create_element(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let tag = arg_str(scope, &args, 0);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.create_element(&tag)));
}

fn cb_create_text_node(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let text = arg_str(scope, &args, 0);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.create_text_node(&text)));
}

fn cb_create_comment(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let text = arg_str(scope, &args, 0);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.create_comment(&text)));
}

fn cb_append_child(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let parent = arg_i32(scope, &args, 0);
    let child = arg_i32(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.append_child(parent, child);
    }
    ret.set_undefined();
}

fn cb_insert_before(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let parent = arg_i32(scope, &args, 0);
    let child = arg_i32(scope, &args, 1);
    let reference = arg_i32(scope, &args, 2);
    if let Some(dom) = bindings(&args) {
        dom.insert_before(parent, child, reference);
    }
    ret.set_undefined();
}

fn cb_remove_child(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let parent = arg_i32(scope, &args, 0);
    let child = arg_i32(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.remove_child(parent, child);
    }
    ret.set_undefined();
}

fn cb_remove(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    if let Some(dom) = bindings(&args) {
        dom.remove(handle);
    }
    ret.set_undefined();
}

fn cb_replace_child(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let parent = arg_i32(scope, &args, 0);
    let new_child = arg_i32(scope, &args, 1);
    let old_child = arg_i32(scope, &args, 2);
    if let Some(dom) = bindings(&args) {
        dom.replace_child(parent, new_child, old_child);
    }
    ret.set_undefined();
}

fn cb_parent_node(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.parent_node(handle)));
}

fn cb_children(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.child_handles(handle, true));
    set_string(scope, &mut ret, &result);
}

fn cb_child_nodes(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.child_handles(handle, false));
    set_string(scope, &mut ret, &result);
}

fn cb_first_child(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let elements_only = args.get(1).boolean_value(scope);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.edge_child(handle, true, elements_only)));
}

fn cb_last_child(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let elements_only = args.get(1).boolean_value(scope);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.edge_child(handle, false, elements_only)));
}

fn cb_next_sibling(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let elements_only = args.get(1).boolean_value(scope);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.sibling(handle, true, elements_only)));
}

fn cb_prev_sibling(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let elements_only = args.get(1).boolean_value(scope);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.sibling(handle, false, elements_only)));
}

fn cb_contains(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let other = arg_i32(scope, &args, 1);
    ret.set_bool(bindings(&args).is_some_and(|dom| dom.contains(handle, other)));
}

fn cb_matches(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let selector = arg_str(scope, &args, 1);
    ret.set_bool(bindings(&args).is_some_and(|dom| dom.matches(handle, &selector)));
}

fn cb_closest(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let selector = arg_str(scope, &args, 1);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.closest(handle, &selector)));
}

fn cb_node_type(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    ret.set_int32(bindings(&args).map_or(0, |dom| dom.node_type(handle)));
}

fn cb_node_name(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.node_name(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_node_value(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.node_value(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_has_attr(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let name = arg_str(scope, &args, 1);
    ret.set_bool(bindings(&args).is_some_and(|dom| dom.has_attr(handle, &name)));
}

fn cb_remove_attr(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let name = arg_str(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.remove_attr(handle, &name);
    }
    ret.set_undefined();
}

fn cb_attr_names(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.attr_names(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_clone_node(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let deep = args.get(1).boolean_value(scope);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.clone_node(handle, deep)));
}

fn cb_rect(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.rect(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_serialize(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let outer = args.get(1).boolean_value(scope);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.serialize(handle, outer));
    set_string(scope, &mut ret, &result);
}

fn cb_computed_style(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let name = arg_str(scope, &args, 1);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.computed_style(handle, &name));
    set_string(scope, &mut ret, &result);
}

fn cb_set_timeout(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let Some(dom) = bindings(&args) else {
        ret.set_int32(0);
        return;
    };
    let Ok(function) = Local::<Function>::try_from(args.get(0)) else {
        ret.set_int32(0);
        return;
    };
    let delay = args.get(1).number_value(scope).unwrap_or(0.0);
    let callback = Global::new(scope, function);
    ret.set_int32(dom.set_timeout(callback, delay) as i32);
}

fn cb_set_interval(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let Some(dom) = bindings(&args) else {
        ret.set_int32(0);
        return;
    };
    let Ok(function) = Local::<Function>::try_from(args.get(0)) else {
        ret.set_int32(0);
        return;
    };
    let delay = args.get(1).number_value(scope).unwrap_or(0.0);
    let callback = Global::new(scope, function);
    ret.set_int32(dom.set_interval(callback, delay) as i32);
}

fn cb_clear_timeout(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let id = arg_i32(scope, &args, 0);
    if let Some(dom) = bindings(&args)
        && id >= 0
    {
        dom.clear_timeout(id as u32);
    }
    ret.set_undefined();
}

fn cb_focus(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    if let Some(dom) = bindings(&args) {
        dom.focus(handle);
    }
    ret.set_undefined();
}

fn cb_blur(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    if let Some(dom) = bindings(&args) {
        dom.blur(handle);
    }
    ret.set_undefined();
}

fn cb_active_element(
    _scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    ret.set_int32(bindings(&args).map_or(-1, DomBindings::active_element));
}

fn cb_focus_next(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let forward = args.get(0).boolean_value(scope);
    ret.set_int32(bindings(&args).map_or(-1, |dom| dom.focus_next(forward)));
}

fn cb_fetch(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let Some(dom) = bindings(&args) else {
        ret.set_undefined();
        return;
    };
    let url = arg_str(scope, &args, 0);
    let Some(resolver) = PromiseResolver::new(scope) else {
        ret.set_undefined();
        return;
    };
    // Return the pending promise now; the event loop fetches + settles it later.
    let promise = resolver.get_promise(scope);
    dom.queue_fetch(url, Global::new(scope, resolver));
    ret.set(promise.into());
}

/// Install the native `__valor_*` functions onto the global object.
///
/// `bindings_ptr` must point to a `DomBindings` that outlives every script
/// execution on this engine. Run the JS prelude (`super::DOM_PRELUDE`) after this
/// to build the ergonomic API on top.
pub(crate) fn install(
    isolate_mut: &mut Isolate,
    context: &Global<Context>,
    bindings_ptr: *const DomBindings,
) {
    v8::scope!(let scope, isolate_mut);
    let local_context: Local<Context> = Local::new(scope, context);
    let scope = &mut ContextScope::new(scope, local_context);
    let global = local_context.global(scope);

    macro_rules! register {
        ($name:expr, $callback:expr) => {{
            // SAFETY: the External merely carries the bindings pointer; it is
            // read back (and null-checked) in `bindings()` before any deref.
            let external = External::new(scope, bindings_ptr as *mut c_void);
            if let Some(function) = Function::builder($callback)
                .data(external.into())
                .build(scope)
                && let Some(key) = V8String::new(scope, $name)
            {
                let _assigned: Option<bool> = global.set(scope, key.into(), function.into());
            }
        }};
    }

    register!("__valor_getElementById", cb_get_element_by_id);
    register!("__valor_querySelector", cb_query_selector);
    register!("__valor_querySelectorAll", cb_query_selector_all);
    register!("__valor_setStyle", cb_set_style);
    register!("__valor_setAttr", cb_set_attr);
    register!("__valor_getAttr", cb_get_attr);
    register!("__valor_setClass", cb_set_class);
    register!("__valor_getClass", cb_get_class);
    register!("__valor_tagName", cb_tag_name);
    register!("__valor_getText", cb_get_text);
    register!("__valor_setText", cb_set_text);
    register!("__valor_setInnerHtml", cb_set_inner_html);
    register!("__valor_ancestors", cb_ancestors);
    register!("__valor_createElement", cb_create_element);
    register!("__valor_createTextNode", cb_create_text_node);
    register!("__valor_createComment", cb_create_comment);
    register!("__valor_appendChild", cb_append_child);
    register!("__valor_insertBefore", cb_insert_before);
    register!("__valor_removeChild", cb_remove_child);
    register!("__valor_remove", cb_remove);
    register!("__valor_replaceChild", cb_replace_child);
    register!("__valor_parentNode", cb_parent_node);
    register!("__valor_children", cb_children);
    register!("__valor_childNodes", cb_child_nodes);
    register!("__valor_firstChild", cb_first_child);
    register!("__valor_lastChild", cb_last_child);
    register!("__valor_nextSibling", cb_next_sibling);
    register!("__valor_prevSibling", cb_prev_sibling);
    register!("__valor_contains", cb_contains);
    register!("__valor_matches", cb_matches);
    register!("__valor_closest", cb_closest);
    register!("__valor_nodeType", cb_node_type);
    register!("__valor_nodeName", cb_node_name);
    register!("__valor_nodeValue", cb_node_value);
    register!("__valor_hasAttr", cb_has_attr);
    register!("__valor_removeAttr", cb_remove_attr);
    register!("__valor_attrNames", cb_attr_names);
    register!("__valor_cloneNode", cb_clone_node);
    register!("__valor_rect", cb_rect);
    register!("__valor_serialize", cb_serialize);
    register!("__valor_computedStyle", cb_computed_style);
    register!("__valor_setTimeout", cb_set_timeout);
    register!("__valor_setInterval", cb_set_interval);
    register!("__valor_clearTimeout", cb_clear_timeout);
    register!("__valor_focus", cb_focus);
    register!("__valor_blur", cb_blur);
    register!("__valor_activeElement", cb_active_element);
    register!("__valor_focusNext", cb_focus_next);
    register!("__valor_fetch", cb_fetch);
}
