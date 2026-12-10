#include <stdio.h>
#include <string.h>

// The source and destination are on the same filesystem. An exchange keeps
// the previous complete bundle at the public path until publication succeeds.
int main(int argc, char **argv) {
    unsigned int flags = RENAME_SWAP;
    if (argc == 4 && strcmp(argv[1], "--first-install") == 0) {
        flags = RENAME_EXCL;
        argv++;
    } else if (argc != 3) {
        return 2;
    }
    if (renamex_np(argv[1], argv[2], flags) == -1) {
        perror("Could not atomically publish macOS app");
        return 1;
    }
    return 0;
}
