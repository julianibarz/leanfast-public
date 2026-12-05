/* Test of lean_mark_persistent_local (embed/runtime/lean-819816b-mark-persistent-local.patch).
   Built and run by test/run.sh against an archive's object.cpp.o. Exit status 0 when every check holds.

   1. Shapes: an ST closure of every kind (ctor, string, array, closure, thunk, ref, pure task, promise,
      scalar array) becomes persistent (rc 0); an MT object inside it and the MT task inside the promise
      keep their counts exactly; an object already persistent is left alone; the return value counts the
      MT objects it stopped at.
   2. An MT root: nothing changes, 1 is returned.
   3. Stock lean_mark_persistent on the same shape without the promise: the MT object's count is
      overwritten with 0 (the hazard of review A2; checked so the contrast stays true). With the
      unresolved promise stock marking does not return at all: it marks the promise's task and then
      waits for its value (lean_task_get), which is why that case is not run on stock.
   4. Race: 4 dedicated tasks inc/dec one MT object 2 million times each while this thread marks 20000 fresh ST
      parents of it. Its count afterwards must be exactly -(1 + 20000): ours plus one kept by each parent. */
#include <lean/lean.h>
int printf(const char *, ...); /* leanc ships no libc headers */

void lean_initialize_runtime_module(void);
size_t lean_mark_persistent_local(lean_object * o);
lean_object * lean_runtime_mark_persistent_local(lean_object * a);
lean_object * lean_io_promise_new(void);

static int failures = 0;
#define CHECK(c, ...) do { if (c) printf("ok   "); else { printf("FAIL "); failures++; } printf(__VA_ARGS__); printf("\n"); } while (0)

static int rc(lean_object * o) { return o->m_rc; }
static lean_object * ctor(unsigned n) { return lean_alloc_ctor(0, n, 0); }
static lean_object * fn1(lean_object * a, lean_object * b) { lean_dec(b); return a; }
static lean_object * mk_ref(lean_object * v) {
    lean_ref_object * r = (lean_ref_object *)lean_alloc_small_object(sizeof(lean_ref_object));
    lean_set_st_header((lean_object *)r, LeanRef, 0);
    r->m_value = v;
    return (lean_object *)r;
}

static lean_object * g_shared;
static lean_object * hammer(lean_object * unit) {
    (void)unit;
    for (int i = 0; i < 2000000; i++) { lean_inc(g_shared); lean_dec(g_shared); }
    return lean_box(0);
}

/* A root holding one of each kind; *mt gets an MT object the root also holds (we keep a ref to it),
   *ptask the MT task inside the promise, *pers an object marked persistent beforehand. */
static lean_object * shape(int with_promise, lean_object ** mt, lean_object ** ptask, lean_object ** pers, lean_object ** sts, int * nsts) {
    int k = 0;
    lean_object * s = lean_mk_string("text");                  sts[k++] = s;
    lean_object * a = lean_mk_empty_array();
    lean_object * ac = ctor(1); lean_ctor_set(ac, 0, lean_box(7)); sts[k++] = ac;
    a = lean_array_push(a, ac);                                 sts[k++] = a;
    lean_object * fixed = lean_mk_string("fixed");             sts[k++] = fixed;
    lean_object * cl = lean_alloc_closure((void *)fn1, 2, 1); lean_closure_set(cl, 0, fixed); sts[k++] = cl;
    lean_object * tv = lean_mk_string("thunk value");          sts[k++] = tv;
    lean_object * th = lean_thunk_pure(tv);                     sts[k++] = th;
    lean_object * rv = ctor(1); lean_ctor_set(rv, 0, lean_box(1)); sts[k++] = rv;
    lean_object * ref = mk_ref(rv);                              sts[k++] = ref;
    lean_object * pv = lean_mk_string("pure task value");      sts[k++] = pv;
    lean_object * pt = lean_task_pure(pv);                       sts[k++] = pt;
    lean_object * pr = lean_box(0);
    if (with_promise) { pr = lean_io_promise_new(); sts[k++] = pr; *ptask = (lean_object *)lean_to_promise(pr)->m_result; }
    lean_object * sa = lean_alloc_sarray(1, 3, 3);              sts[k++] = sa;
    lean_object * m = ctor(1); lean_ctor_set(m, 0, lean_mk_string("mt child"));
    lean_mark_mt(m); lean_inc(m); *mt = m;
    lean_object * p = ctor(1); lean_ctor_set(p, 0, lean_box(2)); lean_mark_persistent(p); *pers = p;
    lean_object * root = ctor(9);
    lean_object * xs[9] = {s, a, cl, th, ref, pt, pr, sa, m};
    for (int i = 0; i < 9; i++) lean_ctor_set(root, i, xs[i]);
    lean_object * r2 = ctor(2); lean_ctor_set(r2, 0, root); lean_ctor_set(r2, 1, p);
    sts[k++] = root; sts[k++] = r2;
    *nsts = k;
    return r2;
}

int main(void) {
    lean_initialize_runtime_module();
    lean_init_task_manager();

    /* 1. shapes */
    lean_object *mt, *ptask, *pers, *sts[32]; int n;
    lean_object * root = shape(1, &mt, &ptask, &pers, sts, &n);
    int mt_before = rc(mt), task_before = rc(ptask);
    size_t stopped = lean_mark_persistent_local(root);
    int all0 = 1; for (int i = 0; i < n; i++) if (rc(sts[i]) != 0) { all0 = 0; printf("  object %d rc %d\n", i, rc(sts[i])); }
    CHECK(all0, "1. all %d ST objects of the closure are persistent", n);
    CHECK(rc(mt) == mt_before && mt_before == -2, "1. the MT object keeps its count (%d, was %d)", rc(mt), mt_before);
    CHECK(rc(ptask) == task_before && task_before < 0, "1. the promise's MT task keeps its count (%d, was %d)", rc(ptask), task_before);
    CHECK(lean_is_st(lean_ctor_get(mt, 0)) == 0 && rc(lean_ctor_get(mt, 0)) < 0, "1. the MT object's child is still MT (%d)", rc(lean_ctor_get(mt, 0)));
    CHECK(rc(pers) == 0, "1. the object already persistent stays persistent");
    CHECK(stopped == 2, "1. stopped at 2 MT objects (returned %zu)", stopped);
    lean_inc(root); lean_dec(root); lean_dec(root); /* no-ops on a persistent object */
    CHECK(rc(root) == 0, "1. inc/dec on the marked root are no-ops");

    /* the @[extern] wrapper: owned value in, the same value out */
    lean_object * w = ctor(1); lean_ctor_set(w, 0, lean_mk_string("w"));
    CHECK(lean_runtime_mark_persistent_local(w) == w && rc(w) == 0 && rc(lean_ctor_get(w, 0)) == 0,
          "1. lean_runtime_mark_persistent_local returns its argument, marked");

    /* 2. an MT root */
    lean_object * m2 = ctor(1); lean_ctor_set(m2, 0, lean_mk_string("x")); lean_mark_mt(m2);
    int m2b = rc(m2), m2c = rc(lean_ctor_get(m2, 0));
    size_t st2 = lean_mark_persistent_local(m2);
    CHECK(st2 == 1 && rc(m2) == m2b && rc(lean_ctor_get(m2, 0)) == m2c, "2. an MT root is left as it was (returned %zu, rc %d)", st2, rc(m2));
    lean_dec(m2);

    /* 3. contrast: stock marking overwrites the MT count */
    lean_object *mt3, *ptask3, *pers3, *sts3[32]; int n3;
    lean_object * root3 = shape(0, &mt3, &ptask3, &pers3, sts3, &n3);
    int b3 = rc(mt3);
    lean_mark_persistent(root3);
    CHECK(b3 == -2 && rc(mt3) == 0, "3. stock lean_mark_persistent sets the MT object's count %d to %d (review A2)", b3, rc(mt3));

    /* 4. race */
    g_shared = ctor(1); lean_ctor_set(g_shared, 0, lean_mk_string("shared")); lean_mark_mt(g_shared);
    lean_object * t[4]; /* dedicated task-manager threads (9) */
    for (int i = 0; i < 4; i++) t[i] = lean_task_spawn_core(lean_alloc_closure((void *)hammer, 1, 0), 9, false);
    const int K = 20000;
    size_t st4 = 0;
    for (int i = 0; i < K; i++) {
        lean_object * p = ctor(2); lean_inc(g_shared); lean_ctor_set(p, 0, g_shared); lean_ctor_set(p, 1, lean_mk_string("p"));
        st4 += lean_mark_persistent_local(p);
    }
    for (int i = 0; i < 4; i++) lean_dec(lean_task_get_own(t[i]));
    CHECK(rc(g_shared) == -(1 + K) && st4 == (size_t)K, "4. under 4 threads of inc/dec the MT count is exact: %d (expected %d), stopped %zu times", rc(g_shared), -(1 + K), st4);

    lean_finalize_task_manager();
    printf(failures ? "FAILED: %d\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}
