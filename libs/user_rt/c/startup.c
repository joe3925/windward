#include <user_api.h>
#include <user_std.h>

extern int main(int argc, char **argv);

static _Atomic(const ProcessStartup *) startup_record;

const ProcessStartup *process_startup(void) {
    return startup_record;
}

LEEWARD_EXCEPTION_DISPATCH(id) {
    ExceptionFrame frame;
    uint32_t code = UINT32_MAX;
    if (exception_read(id, &frame) == OK) {
        code = frame.record.code;
        ExceptionContext context = frame.context;
        uint32_t action = EXCEPTION_CONTINUE_SEARCH;
        if (exception_invoke(0, &frame.record, &context, &action) == LEEWARD_OK &&
            action == EXCEPTION_RESUME && !(frame.record.flags & EXCEPTION_NONCONTINUABLE)) {
            exception_continue(id, &context);
        }
        context = frame.context;
        exception_invoke(1, &frame.record, &context, &action);

        uint64_t addresses[17] = {code};
        size_t count = 0;
        Status status = exception_backtrace(&frame.context, &frame.stack, addresses + 1, 16, &count);
        char message[384] = "Unhandled exception";
        size_t offset = sizeof("Unhandled exception") - 1;
        for (size_t i = 0; i <= count; ++i) {
            message[offset++] = ' ';
            message[offset++] = '0';
            message[offset++] = 'x';
            for (int shift = 60; shift >= 0; shift -= 4) {
                message[offset++] = "0123456789abcdef"[(addresses[i] >> shift) & 15];
            }
        }
        if (status != OK) {
            message[offset++] = ' ';
            message[offset++] = '.';
            message[offset++] = '.';
            message[offset++] = '.';
        }
        message[offset++] = '\n';
        print(message, offset);
    }
    exception_unhandled(id);
    process_exit(code);
}

__declspec(noreturn) void start(const ProcessStartup *startup) {
    uint32_t code = 1;
    if (!startup || (uintptr_t)startup % _Alignof(ProcessStartup) != 0 ||
        startup->version != PROCESS_STARTUP_VERSION) {
        goto exit;
    }

    const size_t length = startup->arguments_length;
    if (length > MAX_STARTUP_BYTES ||
        startup->environment_length > MAX_STARTUP_BYTES - length ||
        (startup->arguments == 0) != (length == 0) ||
        startup->arguments > UINTPTR_MAX - length ||
        (startup->environment == 0) != (startup->environment_length == 0) ||
        startup->environment > UINTPTR_MAX - startup->environment_length) {
        goto exit;
    }

    const uint64_t page = startup->page_size;
    const uint64_t base = startup->heap_base;
    const uint64_t reserve = startup->heap_reserve;
    const uint64_t commit = startup->heap_commit;
    if (!page || (page & (page - 1)) || ((base | reserve | commit) & (page - 1)) ||
        heap_initialize(base, reserve, commit) != LEEWARD_OK) {
        goto exit;
    }

    size_t path_length = 0;
    if (image_path(NULL, 0, &path_length) != IO_STATUS_BUFFER_TOO_SMALL ||
        path_length > PTRDIFF_MAX - length - 2) {
        goto exit;
    }

    uint8_t *bytes = heap_alloc(path_length + length + 2, _Alignof(char));
    if (!bytes) {
        goto exit;
    }
    if (image_path((char *)bytes, path_length, &path_length) != OK) {
        goto free_bytes;
    }
    bytes[path_length] = 0;
    uint8_t *args = bytes + path_length + 1;
    const uint8_t *source = (const uint8_t *)startup->arguments;
    int argc = 1;
    for (size_t i = 0; i < length; ++i) {
        args[i] = source[i];
        if (!args[i] || i + 1 == length) {
            ++argc;
        }
    }
    args[length] = 0;

    char **argv = (char **)heap_alloc((argc + 1) * sizeof(*argv), _Alignof(char *));
    if (!argv) {
        goto free_bytes;
    }
    argv[0] = (char *)bytes;
    for (int i = 1; i < argc; ++i) {
        argv[i] = (char *)args;
        while (*args) {
            ++args;
        }
        ++args;
    }
    argv[argc] = NULL;
    startup_record = startup;
    code = (uint32_t)main(argc, argv);
    startup_record = NULL;
    heap_free((uint8_t *)argv);
    heap_free(bytes);
    thread_detach();
    thread_exit_code(code);

free_bytes:
    heap_free(bytes);
exit:
    process_exit(code);
}
