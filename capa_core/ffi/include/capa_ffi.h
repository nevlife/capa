/* C ABI of capa's Rust core, for the C++ headers in capa/. Not a stable API: it changes with them.
 *
 * A function returning capa_status leaves the message of a failure in capa_last_error() and its
 * errno in capa_last_errno(), both per thread. Strings passed in are capa_str views: ptr may be
 * NULL when len is 0, and need not end in NUL. A `char *` returned goes to capa_string_free. A
 * handle from a capa_*() call goes to its _free (NULL ok); views read out of a handle live as long
 * as it. Pointers must be valid unless a comment says NULL. Nothing here unwinds: a panic aborts.
 */
#ifndef CAPA_FFI_H
#define CAPA_FFI_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum capa_status {
  CAPA_OK = 0,
  CAPA_INVALID_ARGUMENT = 1,
  CAPA_FAILED = 2,
  CAPA_SYSTEM = 3,
} capa_status;

typedef struct capa_str
{
  const char * ptr;
  size_t len;
} capa_str;

const char * capa_last_error(void);
int32_t capa_last_errno(void);
void capa_string_free(char * s);

/* Records */

#define CAPA_WRITER_BIND 0
#define CAPA_WRITER_DAEMON 1

typedef struct capa_task
{
  int32_t tid;
  uint64_t start;
} capa_task;

typedef struct capa_record_entry
{
  capa_str node;
  capa_str group;
  capa_str name;
  int32_t pid;
  int32_t tid;
  uint64_t tid_start;
  bool ask;
  const capa_task * earlier;
  size_t earlier_len;
} capa_record_entry;

typedef struct capa_record_live capa_record_live;
typedef struct capa_tasks capa_tasks;

capa_status capa_record_publish(uint32_t writer, const capa_record_entry * entries, size_t n);
void capa_record_forget_after_fork(void);
capa_record_live * capa_record_read_live(void);
void capa_record_live_free(capa_record_live * l);
size_t capa_record_live_len(const capa_record_live * l);
bool capa_record_live_process(
  const capa_record_live * l, size_t i, int32_t * pid, size_t * entries);
bool capa_record_live_entry(
  const capa_record_live * l, size_t i, size_t j, capa_record_entry * out);
capa_tasks * capa_record_tasks_of(int32_t pid);
void capa_tasks_free(capa_tasks * t);
size_t capa_tasks_len(const capa_tasks * t);
const capa_task * capa_tasks_data(const capa_tasks * t);
capa_status capa_record_daemon_dir(char ** out);
uint64_t capa_task_starttime(int32_t pid, int32_t tid);

#ifdef __cplusplus
}
#endif

#endif /* CAPA_FFI_H */
