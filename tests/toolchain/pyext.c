/* CPython 3.12 C extension compiled inside FerrumOS by the in-guest Clang.
 * The gate imports it with the normal extension loader (dlopen) and checks
 * that the native call returns the expected values. */
#include <Python.h>

static PyObject *probe_add(PyObject *self, PyObject *args)
{
    long a, b;
    (void)self;
    if (!PyArg_ParseTuple(args, "ll", &a, &b))
        return NULL;
    return PyLong_FromLong(a + b);
}

static PyObject *probe_mix(PyObject *self, PyObject *args)
{
    const char *s;
    long n;
    (void)self;
    if (!PyArg_ParseTuple(args, "sl", &s, &n))
        return NULL;
    Py_ssize_t len = (Py_ssize_t)strlen(s);
    return Py_BuildValue("n", (Py_ssize_t)(len + n));
}

static PyMethodDef methods[] = {
    {"add", probe_add, METH_VARARGS, "add two integers"},
    {"mix", probe_mix, METH_VARARGS, "length plus n"},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "_ferrumprobe",
    "FerrumOS in-guest built extension", -1, methods,
    NULL, NULL, NULL, NULL,
};

PyMODINIT_FUNC PyInit__ferrumprobe(void)
{
    return PyModule_Create(&module);
}
