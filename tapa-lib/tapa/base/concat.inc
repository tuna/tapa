// Both targets concatenate integers with the comma operator. Keep its
// writable proxy only when both operands are mutable lvalues. The vendor
// proxy holds references even for const and temporary arguments.
template <int W1, bool S1, int W2, bool S2>
inline auto concat(TAPA_INT_BASE<W1, S1>& hi, TAPA_INT_BASE<W2, S2>& lo) {
  return (hi, lo);
}

template <int W1, bool S1, int W2, bool S2>
inline u<W1 + W2> concat(const TAPA_INT_BASE<W1, S1>& hi,
                         const TAPA_INT_BASE<W2, S2>& lo) {
  return (hi, lo);
}

#undef TAPA_INT_BASE
