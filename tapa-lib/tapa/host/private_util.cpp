// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include "tapa/host/private_util.h"

#include <climits>
#include <cstdlib>
#include <functional>
#include <istream>
#include <set>
#include <string>
#include <string_view>
#include <thread>
#include <utility>

#ifdef __APPLE__
#include <sys/sysctl.h>
#else
#include <sched.h>

#include <fstream>
#endif

namespace tapa::internal {

std::string StrCat(std::initializer_list<std::string_view> pieces) {
  size_t total_length = 0;
  for (std::string_view piece : pieces) total_length += piece.size();
  std::string text;
  text.reserve(total_length);
  for (std::string_view piece : pieces) text += piece;
  return text;
}

int count_physical_cores(std::istream& cpuinfo,
                         const std::function<bool(int)>& allowed) {
  // A core is a (package, core id) pair; core ids repeat across packages.
  std::string line;
  int processor = -1;
  int package = 0;
  std::set<std::pair<int, int>> cores;
  while (std::getline(cpuinfo, line)) {
    const auto colon = line.find(':');
    if (colon == std::string::npos || colon + 1 == line.size()) continue;
    const auto first = line.find_first_not_of(" \t");
    if (first >= colon) continue;
    const auto last = line.find_last_not_of(" \t", colon - 1);
    const auto key = std::string_view(line).substr(first, last - first + 1);
    const auto value = [&] { return std::stoi(line.substr(colon + 1)); };
    if (key == "processor") {
      processor = value();
      package = 0;
    } else if (key == "physical id") {
      package = value();
    } else if (key == "core id" && allowed(processor)) {
      cores.emplace(package, value());
    }
  }
  return cores.size();
}

int get_physical_core_count() {
#ifdef __APPLE__
  int count = 0;
  size_t size = sizeof(count);
  if (sysctlbyname("hw.physicalcpu", &count, &size, nullptr, 0) == 0 &&
      count > 0) {
    return count;
  }
  return std::thread::hardware_concurrency();
#else
  cpu_set_t mask;
  const bool masked = sched_getaffinity(0, sizeof(mask), &mask) == 0;
  std::ifstream cpuinfo("/proc/cpuinfo");
  const int count = count_physical_cores(cpuinfo, [&](int processor) {
    return !masked || (processor >= 0 && processor < CPU_SETSIZE &&
                       CPU_ISSET(processor, &mask));
  });
  if (count > 0) return count;
  if (masked) return CPU_COUNT(&mask);
  return std::thread::hardware_concurrency();
#endif
}

int get_worker_count(const char* concurrency) {
  // Keep the decimal prefix accepted by atoi, but check it before narrowing.
  const auto count = concurrency ? std::strtoll(concurrency, nullptr, 10)
                                 : get_physical_core_count();
  return count > 0 && count <= INT_MAX ? static_cast<int>(count) : 1;
}

}  // namespace tapa::internal
