// The marketplace's addresses (plan 16 A8, §11.2 P1, §11.4 P3), in a module
// of their own so the project settings can link to the builder without
// pulling the catalog screen into their chunk.
export const MARKETPLACE_PATH = '/-/marketplace';

export const partUrl = (slug: string) => `${MARKETPLACE_PATH}/${encodeURIComponent(slug)}`;

/** "部品を作る" (plan 16 §11.2 P1): a new part, or a new version of `name`. */
export const AUTHOR_PATH = `${MARKETPLACE_PATH}/-/author`;
export const authorUrl = (name?: string) =>
  name === undefined ? AUTHOR_PATH : `${AUTHOR_PATH}?name=${encodeURIComponent(name)}`;

/** The builder (plan 16 §11.4 P3): a base → slot swaps → save / ZIP / apply.
 * Under `-/` like the author page, so no part slug can shadow it. */
export const BUILDER_PATH = `${MARKETPLACE_PATH}/-/builder`;
/** The caller's own agent models. */
export const MODELS_PATH = `${MARKETPLACE_PATH}/-/models`;

/** The builder opened on a base (`slug@version`) or on a saved version. */
export function builderUrl(from?: { base: string } | { model: number; version: number }): string {
  if (from === undefined) return BUILDER_PATH;
  const p = new URLSearchParams();
  if ('base' in from) p.set('base', from.base);
  else {
    p.set('model', String(from.model));
    p.set('version', String(from.version));
  }
  return `${BUILDER_PATH}?${p.toString()}`;
}
