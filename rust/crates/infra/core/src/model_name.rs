//! The name a model goes by: the usage page groups a model's rows on it, and the price table finds its row by it.

/// The last `/` segment minus a trailing ` (provider)` suffix, with its case kept.
pub fn model_leaf(model: &str) -> &str {
  let leaf = model.rsplit('/').next().expect("rsplit yields at least one piece");
  let Some(inner) = leaf.strip_suffix(')') else {
    return leaf;
  };
  let Some(open) = inner.rfind('(') else {
    return leaf;
  };
  if inner[open + 1..].contains(')') {
    return leaf;
  }
  leaf[..open].trim_end()
}

/// The name a model's rows group on: the model leaf's full case fold. The fold covers Unicode's `CaseFolding`
/// table, so names whose letters the upper-then-lower round trip spells differently
/// (`ı` stays itself, `ẞ` folds to `ss`) group on their folded spelling.
pub fn canonical_model(model: &str) -> String {
  caseless::default_case_fold_str(model_leaf(model))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn canonical_model_casefolds_the_leaf() {
    assert_eq!(canonical_model("zai-org/GLM-5.3-Flash"), "glm-5.3-flash");
    assert_eq!(canonical_model("Kimi-K3 (lab-demo-01)"), "kimi-k3");
    assert_eq!(canonical_model("a/b/ß-Model"), "ss-model");
    assert_eq!(canonical_model("ẞ-Model"), "ss-model");
    assert_eq!(canonical_model("ı-Model"), "ı-model");
    assert_eq!(canonical_model("ST-Model"), canonical_model("ﬅ-Model"));
  }

  #[test]
  fn model_leaf_drops_the_path_and_the_provider_suffix() {
    assert_eq!(model_leaf("zai-org/GLM-5.3-Flash"), "GLM-5.3-Flash");
    assert_eq!(model_leaf("Kimi-K3 (lab-demo-01)"), "Kimi-K3");
    assert_eq!(model_leaf("a (b) (c)"), "a (b)");
    assert_eq!(model_leaf("claude-fable-5-1"), "claude-fable-5-1");
  }
}
