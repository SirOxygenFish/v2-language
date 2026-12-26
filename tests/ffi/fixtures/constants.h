/* For constants.v2. */
#define THREE 1 + 2
#define SIX (THREE * 2 + 1)
#define ALL_BITS (~0U)
#define TOP_BIT ((uint32_t)1 << 31)
#define MASK (0xF0 | 1 << 2)
#define WRAPPED ((uint8_t)-1)
#define VERSION "1." "2"
#define RATIO -2.5e-1
#define LETTER 'x'
#define TWICE(n) ((n) * 2)
#define LOOP do { } while (0)
#define GONE 1
#undef GONE
#define HUGE_BITS 0xFFFFFFFFFFFFFFFFu
#define NOWHERE ((void *)0)
#define LAST_PLACE ((void *)-1)
typedef void (*destructor)(void *);
#define TRANSIENT ((destructor)-1)
#define WIDE TWICE(21)
#define TEXT(x) #x
#define JOINED TEXT(a) " " TEXT(b)
#define OPEN TWICE(
void *memchr(const void *s, int c, unsigned long n);
#define PING PONG
#define PONG PING
enum color { RED = 1, GREEN, BLUE = GREEN << 2 };
#define FIRST_COLOR RED
long int (labs)(long int n);
int toupper(int c);
#define toupper 5
#define EPSILON ((double)2.22044604925031308084726333618164062e-16L)
#define GAMMA ((float)2.2)
#define LINE_END "\r\n"
#define ESCAPED "\x41\102\t\"\\\?"
#define ESCAPE '\033'
#define MINUS '\xff'
#define NEEDS_SIZE sizeof(int)
/* As SDL has its keys; and one V2 can't work out. */
enum key { KEY_NONE, KEY_RETURN = '\r', KEY_ESCAPE = '\x1B', KEY_QUOTE = '\'', KEY_AFTER, KEY_SIZE = sizeof(long), KEY_NEXT, KEY_A = 'a', KEY_B };
typedef enum { ROW_END = '\n' } row_end;
int isalpha(row_end c);
