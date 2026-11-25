/* FerrumOS SDK ctype.h (ASCII only; no locale). */
#ifndef FERRUM_CTYPE_H
#define FERRUM_CTYPE_H

#ifdef __cplusplus
extern "C" {
#endif

int isalpha(int c);
int isdigit(int c);
int isalnum(int c);
int isspace(int c);
int isupper(int c);
int islower(int c);
int isprint(int c);
int ispunct(int c);
int isxdigit(int c);
int tolower(int c);
int toupper(int c);

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_CTYPE_H */
