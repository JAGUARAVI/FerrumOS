/* Node.js N-API addon compiled inside FerrumOS by the in-guest Clang.
 * Node 18 loads it through process.dlopen/require; the gate calls add(20,22)
 * and mix("ferrum", 1) to prove the addon is real native code. */
#include <node_api.h>
#include <string.h>

static napi_value Add(napi_env env, napi_callback_info info)
{
    size_t argc = 2;
    napi_value argv[2];
    int64_t a = 0, b = 0;
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    napi_get_value_int64(env, argv[0], &a);
    napi_get_value_int64(env, argv[1], &b);
    napi_value out;
    napi_create_int64(env, a + b, &out);
    return out;
}

static napi_value Mix(napi_env env, napi_callback_info info)
{
    size_t argc = 2;
    napi_value argv[2];
    char s[64] = {0};
    size_t len = 0;
    int32_t n = 0;
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    napi_get_value_string_utf8(env, argv[0], s, sizeof s, &len);
    napi_get_value_int32(env, argv[1], &n);
    napi_value out;
    napi_create_int64(env, (int64_t)strlen(s) + n, &out);
    return out;
}

NAPI_MODULE_INIT()
{
    napi_value fn;
    napi_create_function(env, "add", NAPI_AUTO_LENGTH, Add, NULL, &fn);
    napi_set_named_property(env, exports, "add", fn);
    napi_create_function(env, "mix", NAPI_AUTO_LENGTH, Mix, NULL, &fn);
    napi_set_named_property(env, exports, "mix", fn);
    return exports;
}
