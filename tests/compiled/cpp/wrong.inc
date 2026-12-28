// build_error.v2's header: a template for what has a size(), a macro, and with WRONG an error of its own.
template <class T> int count(const T& x) {
    return x.size();
}
#define COUNTED(x) count(x)
#ifdef WRONG
inline int wrong() { return not_declared; }
#endif
