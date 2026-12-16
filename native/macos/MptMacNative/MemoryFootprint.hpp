#pragma once

#include <algorithm>
#include <cstdint>
#include <map>
#include <optional>
#include <string>
#include <vector>
#ifdef __APPLE__
#include <libproc.h>
#include <sys/resource.h>
#include <unistd.h>
#endif

namespace mpt::memory {
struct Process {
    int pid;
    int parent;
    uint64_t started;
    std::string executable;
    bool operator==(const Process& other) const {
        return pid == other.pid && parent == other.parent && started == other.started &&
               executable == other.executable;
    }
};
using Processes = std::map<int, Process>;

inline Processes group(const std::vector<Process>& processes, const std::string& app) {
    Processes result;
    if (app.empty() || app.front() != '/' || app.back() == '/') return result;
    const auto prefix = app + "/";
    for (const auto& p : processes) {
        if (p.executable.compare(0, prefix.size(), prefix) == 0) result.emplace(p.pid, p);
    }
    // Tools can start helpers outside the bundle. Include their descendants
    // even when the process list is in reverse order. Ignore other installs.
    for (;;) {
        const size_t before = result.size();
        for (const auto& p : processes) {
            if (result.count(p.parent)) result.emplace(p.pid, p);
        }
        if (result.size() == before) return result;
    }
}

struct Row { Process process; uint64_t bytes; };
struct Snapshot { std::vector<Row> rows; uint64_t total = 0; };

template<typename Enumerate, typename Read>
std::optional<Snapshot> measure(int owner, Enumerate enumerate, Read read) {
    const auto group = enumerate();
    if (!group.count(owner)) return std::nullopt;
    Snapshot result;
    for (const auto& entry : group) {
        const auto bytes = read(entry.first);
        if (!bytes) return std::nullopt;
        result.rows.push_back({entry.second, *bytes});
        result.total += *bytes;
    }
    if (enumerate() != group) return std::nullopt;
    std::sort(result.rows.begin(), result.rows.end(), [](const Row& a, const Row& b) {
        return a.bytes != b.bytes ? a.bytes > b.bytes : a.process.pid < b.process.pid;
    });
    return result;
}

#ifdef __APPLE__
inline Processes currentGroup(const std::string& app) {
    // Only same-user process identities. No command lines, windows or polling.
    const auto uid = geteuid();
    const int needed = proc_listpids(PROC_UID_ONLY, uid, nullptr, 0);
    if (needed <= 0) return {};
    std::vector<int> pids(needed / sizeof(int) + 64);
    const int capacity = static_cast<int>(pids.size() * sizeof(int));
    const int length = proc_listpids(PROC_UID_ONLY, uid, pids.data(), capacity);
    if (length <= 0 || length >= capacity) return {};
    pids.resize(length / sizeof(int));
    std::vector<Process> all;
    all.reserve(pids.size());
    for (int pid : pids) {
        if (pid <= 0) continue;
        struct proc_bsdinfo bsd{};
        if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &bsd, sizeof(bsd)) != sizeof(bsd)) continue;
        char path[PROC_PIDPATHINFO_MAXSIZE];
        const int count = proc_pidpath(pid, path, sizeof(path));
        all.push_back({pid, static_cast<int>(bsd.pbi_ppid), bsd.pbi_start_tvsec * 1000000 + bsd.pbi_start_tvusec,
                       count > 0 ? std::string(path, count) : std::string()});
    }
    return group(all, app);
}

inline std::optional<Snapshot> current(const std::string& app) {
    return measure(getpid(), [&] { return currentGroup(app); }, [](int pid) -> std::optional<uint64_t> {
        struct rusage_info_v0 info{};
        if (proc_pid_rusage(pid, RUSAGE_INFO_V0, reinterpret_cast<rusage_info_t*>(&info)) != 0 ||
            info.ri_proc_start_abstime == 0 || info.ri_proc_exit_abstime != 0) return std::nullopt;
        return info.ri_phys_footprint;
    });
}
#endif
} // namespace mpt::memory
