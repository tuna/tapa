// The two AI Engine representations share their public operations and
// product capture. A native product may hold either a lane or a vector.
static constexpr int length = N;
static constexpr int width = widthof<T>() * N;
using value_type = T;

vector_type v;

vec_t() = default;
TAPA_AIE_INLINE vec_t(const vector_type& x) : v(x) {}
template <typename Left = vector_type>
TAPA_AIE_INLINE vec_t(const product<Left>& p) : v(p.eval()) {}
TAPA_AIE_INLINE operator vector_type() const { return v; }

TAPA_AIE_INLINE T operator[](int pos) const { return get(pos); }
TAPA_AIE_INLINE vec_t& operator=(T value) {
  set(value);
  return *this;
}

// Each signature names both the native instruction operand and the
// corresponding lane of the array representation.
TAPA_AIE_ADD_SUB(+, add, const vec_t&, b.v, b.v[i])
TAPA_AIE_ADD_SUB(-, sub, const vec_t&, b.v, b.v[i])
TAPA_AIE_ADD_SUB(+, add, T, static_cast<lane_type>(b), b)
TAPA_AIE_ADD_SUB(-, sub, T, static_cast<lane_type>(b), b)
#undef TAPA_AIE_ADD_SUB

friend TAPA_AIE_INLINE product<> operator*(const vec_t& a, const vec_t& b) {
  return {a.v, b.v};
}
friend TAPA_AIE_INLINE product<> operator*(const vec_t& a, T b) {
  return {a.v, broadcast(b)};
}
friend TAPA_AIE_INLINE product<> operator*(T a, const vec_t& b) {
  return {broadcast(a), b.v};
}

// Keep scalar and vector updates distinct from the fused product overloads.
#define TAPA_AIE_COMPOUND(op)                                 \
  TAPA_AIE_INLINE vec_t& operator op## = (const vec_t& rhs) { \
    return *this = *this op rhs;                              \
  }                                                           \
  TAPA_AIE_INLINE vec_t& operator op## = (T rhs) {            \
    return *this = *this op rhs;                              \
  }

TAPA_AIE_COMPOUND(+)
TAPA_AIE_COMPOUND(-)
TAPA_AIE_COMPOUND(*)
#undef TAPA_AIE_COMPOUND

template <typename Left = vector_type>
TAPA_AIE_INLINE vec_t& operator+=(const product<Left>& p) {
  v = p.mac(v, /*sub=*/false);
  return *this;
}
template <typename Left = vector_type>
TAPA_AIE_INLINE vec_t& operator-=(const product<Left>& p) {
  v = p.mac(v, /*sub=*/true);
  return *this;
}
