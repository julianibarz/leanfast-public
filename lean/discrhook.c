/* The stock index builds of `exact?`, `apply?` and `rw?` made stoppable (Leanfast/Image.lean, "A cancelled
   check's own index build").

   Static link (LF_STATIC_LEAN=1): `-Wl,--wrap=l_Lean_Meta_LazyDiscrTree_findMatches___redArg` and
   `..._findMatchesExt___redArg` send their callers in libLean.a (LibrarySearch.c.o, Rewrites.c.o: the only
   ones, and in other objects than the definitions, so every call is redirected) here, and `__real_` is the
   stock function. Elsewhere (libleanshared) nothing is wrapped and the stock functions run as they are.

   The stock functions take `ref` and the four monad arguments (Meta.Context, Meta.State, Core.Context,
   Core.State) borrowed and the others owned; the Lean side (`@[export]`) takes all of them owned, and calls
   the stock function back through `lf_dt_real_*`, which takes them as the stock function does. */
#include <lean/lean.h>

typedef lean_object *o;

extern o __real_l_Lean_Meta_LazyDiscrTree_findMatches___redArg(o, o, o, o, o, o, o, o, o, o) __attribute__((weak));
extern o __real_l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg(o, o, o, o, o, o, o, o, o, o, o, o)
    __attribute__((weak));
/* Leanfast/Image.lean; the first argument is the erased type (α; α and β). */
extern o lf_dt_find_matches(o, o, o, o, o, o, o, o, o, o, o);
extern o lf_dt_find_matches_ext(o, o, o, o, o, o, o, o, o, o, o, o, o, o);

/* ref, addEntry, droppedKeys, constantsPerTask, droppedEntriesRef, ty; then the four monad arguments */
LEAN_EXPORT o __wrap_l_Lean_Meta_LazyDiscrTree_findMatches___redArg(o ref, o add, o dk, o n, o d, o ty, o mctx,
                                                                    o ms, o cctx, o cs) {
    lean_inc(ref); lean_inc(mctx); lean_inc(ms); lean_inc(cctx); lean_inc(cs);
    return lf_dt_find_matches(lean_box(0), ref, add, dk, n, d, ty, mctx, ms, cctx, cs);
}

/* moduleTreeRef, ref, addEntry, droppedKeys, constantsPerTask, droppedEntriesRef, adjustResult, ty; then the
   four monad arguments */
LEAN_EXPORT o __wrap_l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg(o m, o ref, o add, o dk, o n, o d, o adj,
                                                                       o ty, o mctx, o ms, o cctx, o cs) {
    lean_inc(ref); lean_inc(mctx); lean_inc(ms); lean_inc(cctx); lean_inc(cs);
    return lf_dt_find_matches_ext(lean_box(0), lean_box(0), m, ref, add, dk, n, d, adj, ty, mctx, ms, cctx, cs);
}

LEAN_EXPORT o lf_dt_real_find_matches(o ref, o add, o dk, o n, o d, o ty, o mctx, o ms, o cctx, o cs) {
    return __real_l_Lean_Meta_LazyDiscrTree_findMatches___redArg(ref, add, dk, n, d, ty, mctx, ms, cctx, cs);
}

LEAN_EXPORT o lf_dt_real_find_matches_ext(o m, o ref, o add, o dk, o n, o d, o adj, o ty, o mctx, o ms, o cctx,
                                          o cs) {
    return __real_l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg(m, ref, add, dk, n, d, adj, ty, mctx, ms, cctx,
                                                                    cs);
}

/* Whether the wrap is in this link (1) or the stock functions run unwrapped (0). */
LEAN_EXPORT uint8_t lf_dt_wrapped(void) {
    return &__real_l_Lean_Meta_LazyDiscrTree_findMatches___redArg != 0 &&
           &__real_l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg != 0;
}
