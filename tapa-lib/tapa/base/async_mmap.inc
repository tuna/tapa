// The host and analysis use the same five channels in the same order.
public:
using addr_t = int64_t;
using resp_t = uint8_t;

private:
mmap<T> buffer_;

// Log each finite channel under its invoke binding.
template <typename U>
static internal::basic_stream<U> channel(const std::string& name) {
  return {name, internal::simulation<U, 64>,
          internal::join_path(internal::binding_log_prefix(), name)};
}

explicit async_mmap(const mmap<T>& mem) : buffer_(mem) {}

public:
/// Read address channel: write an element index, or a `burst` of
/// consecutive elements, to trigger an async read.
internal::request_ostream read_addr{channel<burst>("read_addr")};
/// Read data channel: read the data returned by a prior read request.
istream<T> read_data{channel<T>("read_data")};
/// Write address channel: write an element index, or a `burst` of
/// consecutive elements, to trigger an async write.
internal::request_ostream write_addr{channel<burst>("write_addr")};
/// Write data channel: write data to supply to the pending write request.
ostream<T> write_data{channel<T>("write_data")};
/// Write response channel: read to consume a write-completion
/// acknowledgement.
istream<resp_t> write_resp{channel<resp_t>("write_resp")};
