#include "../../native/macos/MptMacNative/MemoryFootprint.hpp"
#include <cassert>
#include <cstdio>
#ifdef __APPLE__
#include <limits.h>
#include <spawn.h>
#include <sys/wait.h>
#include <csignal>
#include <cstdlib>
extern char **environ;
#endif

using namespace mpt::memory;

int main(int argc, char **argv) {
    const std::string app = "/Apps/MyPowerTools.app";
    const std::vector<Process> processes = {
        {50, 40, 123, "/usr/bin/child"}, {40, 10, 100, "/usr/bin/tool"},
        {30, 1, 90, "/Apps/MyPowerTools.app.bak/Contents/MacOS/MyPowerTools.Runner"},
        {20, 1, 80, app + "/Contents/MacOS/Service"}, {10, 1, 70, app + "/Contents/MacOS/Runner"}};
    auto selected = group(processes, app);
    assert(selected.size() == 4 && !selected.count(30) && selected.count(50));
    assert(group(processes, "").empty());
    auto enumerate = [&] { return selected; };
    auto read = [](int pid) -> std::optional<uint64_t> { return pid; };
    auto sample = measure(10, enumerate, read);
    assert(sample && sample->total == 120 && sample->rows.front().process.pid == 50);
    assert(!measure(30, enumerate, read));
    assert(!measure(10, enumerate, [](int) { return std::optional<uint64_t>{}; }));
    int calls = 0;
    assert(!measure(10, [&] {
        if (++calls == 2) ++selected.at(40).started;
        return selected;
    }, read));
#ifdef __APPLE__
    // The executable lives alone in a temporary directory. Include one
    // outside child and compare the native total with an independent sum.
    assert(argc == 2);
    char path[PATH_MAX];
    assert(realpath(argv[1], path));
    char file[] = "/bin/sleep", duration[] = "15";
    char *args[] = {file, duration, nullptr};
    pid_t child;
    assert(posix_spawn(&child, file, nullptr, nullptr, args, environ) == 0);
    auto live = current(path);
    kill(child, SIGTERM);
    waitpid(child, nullptr, 0);
    assert(live && live->rows.size() == 2);
    assert(live->rows[0].bytes + live->rows[1].bytes == live->total && live->total > 0);
    assert(live->rows[0].process.pid == child || live->rows[1].process.pid == child);
    auto alone = current(path);
    assert(alone && alone->rows.size() == 1 && alone->rows[0].process.pid == getpid());
#endif
    std::puts("Native process selection, identity changes and footprint accounting passed.");
}
