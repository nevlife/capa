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

/* The C++ structs. Enums are their C++ numbers; an unknown one is CAPA_INVALID_ARGUMENT. */

typedef struct capa_options
{
  uint32_t policy;
  int32_t priority;
  const uint32_t * cpus;
  size_t cpus_len;
  uint32_t children;
} capa_options;

typedef struct capa_stage
{
  capa_str node;
  capa_str group;
  capa_str holds_subscription;
  capa_str holds_service;
  capa_str name;
  uint32_t kind;
  bool external;
  int32_t expect_priority;
  capa_str match_irq;
  capa_str match_process;
  capa_str match_arg;
  capa_str match_thread;
  const uint32_t * children_cpus;
  size_t children_cpus_len;
  capa_options opts;
  uint32_t strict;
  int64_t deadline_ms;
  int64_t deadline_step_ns;
  int32_t deadline_group;
  int32_t deadline_group_cpus;
  capa_str chain;
} capa_stage;

typedef struct capa_thread_state
{
  int32_t policy;
  int32_t priority;
  const uint32_t * cpus;
  size_t cpus_len;
  bool reset_on_fork;
} capa_thread_state;

typedef struct capa_finding
{
  capa_str id;
  uint32_t verdict;
  capa_str detail;
} capa_finding;

typedef struct capa_report capa_report;
/* A loaded chain file; NULL is the empty spec. */
typedef struct capa_spec capa_spec;

void capa_report_free(capa_report * r);
size_t capa_report_len(const capa_report * r);
bool capa_report_finding(const capa_report * r, size_t i, capa_finding * out);

/* Host */

capa_status capa_host_preflight_spec(capa_str root, const capa_spec * s, capa_report ** out);
capa_status capa_host_verify_now(
  capa_str root, int32_t tid, const capa_thread_state * st, capa_report ** out);
capa_status capa_host_verify_window(
  const capa_stage * st, int32_t tid, int64_t window_ms, capa_report ** out);

/* Apply and read back */

#define CAPA_MAX_CPUS 1024

typedef struct capa_observed
{
  int32_t policy;
  int32_t priority;
  bool reset_on_fork;
  size_t cpus_len;
  uint32_t cpus[CAPA_MAX_CPUS];
} capa_observed;

capa_status capa_options_validate(const capa_options * opts);
capa_status capa_apply_to(int32_t tid, const capa_options * opts);
void capa_current(capa_observed * out);
int32_t capa_this_tid(void);
capa_status capa_observe(int32_t tid, capa_observed * out);
capa_status capa_preflight_at(
  capa_str root, int32_t tid, const capa_options * opts, int32_t control_priority, uint32_t strict,
  capa_report ** out);
char * capa_mismatch(const capa_options * opts, const capa_thread_state * got);
capa_status capa_apply_checked_to(
  int32_t tid, const capa_options * opts, uint32_t strict, int32_t control_priority,
  capa_report ** out);
char * capa_report_text(const capa_finding * findings, size_t n);

/* Chain file */

/* None, in a size_t answer. */
#define CAPA_NONE SIZE_MAX

typedef struct capa_group_content
{
  bool is_default;
  const capa_str * subscriptions;
  size_t subscriptions_len;
  const capa_str * services;
  size_t services_len;
} capa_group_content;

capa_status capa_spec_load(capa_str path, bool from_env, capa_spec ** out);
void capa_spec_free(capa_spec * s);
size_t capa_spec_len(const capa_spec * s);
bool capa_spec_stage(const capa_spec * s, size_t i, capa_stage * out);
size_t capa_spec_chains(const capa_spec * s);
bool capa_spec_chain(const capa_spec * s, size_t c, const size_t ** stages, size_t * len);
size_t capa_spec_find(const capa_spec * s, capa_str target, capa_str group);
capa_status capa_spec_stage_index(
  const capa_spec * s, capa_str target, capa_str group, size_t * out);
size_t capa_spec_external(const capa_spec * s, size_t * out);
capa_status capa_spec_declared(
  const capa_spec * s, capa_str node, const capa_group_content * groups, size_t n, size_t * out);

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
