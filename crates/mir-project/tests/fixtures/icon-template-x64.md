# Windows export test template

`icon-template-x64.pe` is an original PE32+ console program with an empty entry point, MIR export capability markers, and a neutral-language RCDATA resource. The tests read and customize its bytes on the build host. It contains no third-party player or game code.

The C source is

```c
__declspec(dllexport) const char capabilities[] =
    "MIR_PLAYER_GAME_ICON_SLOTS_1 MIR_PLAYER_PACKAGE_V2_PNG "
    "MIR_PLAYER_RIGIDBODY2D_1";
void entry(void) {}
```

The resource file is

```rc
LANGUAGE 0, 0
87 RCDATA { "MIR-fixture-resource" }
```

With these files saved as `template.c` and `template.rc`, build using LLVM and LLD.

```sh
clang --target=x86_64-pc-windows-msvc -c template.c -o template.obj
llvm-rc /FO template.res template.rc
lld-link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:template.exe template.obj template.res
cp template.exe icon-template-x64.pe
```
