#include <sched.h>

#include <cstdio>
#include <thread>
#include <vector>

#include "App.h"

// One app per CPU. They share the port: uSockets sets SO_REUSEPORT.
static void serve() {
    uWS::App()
        .get("/*", [](auto *res, auto *) {
            res->writeHeader("Content-Type", "text/plain; charset=utf-8")->end("Hello, World!");
        })
        .listen("127.0.0.1", 8080, [](auto *socket) { if (!socket) std::exit(1); })
        .run();
}

int main() {
    cpu_set_t cpus;
    if (sched_getaffinity(0, sizeof(cpus), &cpus) != 0) {
        std::perror("sched_getaffinity"); // e.g. a kernel for more than 1024 CPUs
        return 1;
    }
    std::vector<std::thread> threads;
    for (int i = 0; i < CPU_COUNT(&cpus); i++) threads.emplace_back(serve);
    for (auto &thread : threads) thread.join();
}
