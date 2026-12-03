/* CPython 3.12 embedding gate compiled and run inside FerrumOS.
 *
 * The binary links the guest libpython3.12.so.1.0 from /disk/lib and starts an
 * interpreter with Py_InitializeFromConfig, executes real Python code and
 * finalizes it.  This is the embedding half of the CPython C API proof;
 * pyext.c is the extension-module half.
 */
#include <Python.h>
#include <stdio.h>
#include <string.h>

static const char *program =
    "import json, sys\n"
    "values = [i * i for i in range(100)]\n"
    "total = sum(values)\n"
    "assert total == 328350, total\n"
    "assert sys.version_info[:2] == (3, 12), sys.version\n"
    "print('PYEMBED-CODE', sys.version.split()[0],\n"
    "      json.dumps({'total': total, 'ferrum': True}, sort_keys=True))\n";

int main(void)
{
    PyConfig config;
    PyConfig_InitPythonConfig(&config);
    /* The installed stdlib carries its package-owned .pyc files; a gate run
     * must not rewrite them under /disk/tc/python. */
    config.write_bytecode = 0;
    PyStatus status =
        PyConfig_SetString(&config, &config.home, L"/disk/tc/python");
    if (!PyStatus_Exception(status))
        status = Py_InitializeFromConfig(&config);
    PyConfig_Clear(&config);
    if (PyStatus_Exception(status)) {
        fprintf(stderr, "PYEMBED: init failed: %s\n",
                status.err_msg ? status.err_msg : "unknown");
        return 1;
    }
    if (!Py_IsInitialized()) {
        fprintf(stderr, "PYEMBED: Py_InitializeFromConfig failed\n");
        return 1;
    }
    const int rc = PyRun_SimpleString(program);
    const int still = Py_IsInitialized();
    const char *version = Py_GetVersion();
    Py_Finalize();
    if (rc != 0 || !still) {
        fprintf(stderr, "PYEMBED: PyRun_SimpleString rc=%d\n", rc);
        return 2;
    }
    printf("PYEMBED lib=%s\n", version);
    printf("PYEMBED OK\n");
    return 0;
}
