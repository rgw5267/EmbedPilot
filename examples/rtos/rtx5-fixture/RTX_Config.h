/* RTX5 configuration for N32G451VE fixture (Apache-2.0 compatible local config header).
 * Self-contained set of RTX5 v5.9 configuration macros matching Config/RTX_Config.h defaults
 * except OS_STACK_WATERMARK=1 and OS_DYNAMIC_MEM_SIZE=24576.
 */
#ifndef RTX_CONFIG_H_
#define RTX_CONFIG_H_

#define OS_DYNAMIC_MEM_SIZE         24576
#define OS_TICK_FREQ                1000
#define OS_ROBIN_ENABLE             1
#define OS_ROBIN_TIMEOUT            5
#define OS_SAFETY_FEATURES          0
#define OS_SAFETY_CLASS             0
#define OS_EXECUTION_ZONE           0
#define OS_THREAD_WATCHDOG          0
#define OS_OBJ_PTR_CHECK            0
#define OS_SVC_PTR_CHECK            0
#define OS_ISR_FIFO_QUEUE           16
#define OS_OBJ_MEM_USAGE            0
#define OS_THREAD_OBJ_MEM           0
#define OS_THREAD_NUM               8
#define OS_THREAD_DEF_STACK_NUM     0
#define OS_THREAD_USER_STACK_SIZE   0
#define OS_STACK_SIZE               2048
#define OS_IDLE_THREAD_STACK_SIZE   512
#define OS_IDLE_THREAD_TZ_MOD_ID    0
#define OS_IDLE_THREAD_CLASS        0
#define OS_IDLE_THREAD_ZONE         0
#define OS_STACK_CHECK              1
#define OS_STACK_WATERMARK          1
#define OS_PRIVILEGE_MODE           0
#define OS_TIMER_OBJ_MEM            0
#define OS_TIMER_NUM                1
#define OS_TIMER_THREAD_PRIO        40
#define OS_TIMER_THREAD_STACK_SIZE  512
#define OS_TIMER_THREAD_TZ_MOD_ID   0
#define OS_TIMER_THREAD_CLASS       0
#define OS_TIMER_THREAD_ZONE        0
#define OS_TIMER_CB_QUEUE           4
#define OS_EVFLAGS_OBJ_MEM          0
#define OS_EVFLAGS_NUM              1
#define OS_MUTEX_OBJ_MEM            0
#define OS_MUTEX_NUM                1
#define OS_SEMAPHORE_OBJ_MEM        0
#define OS_SEMAPHORE_NUM            1
#define OS_MEMPOOL_OBJ_MEM          0
#define OS_MEMPOOL_NUM              1
#define OS_MEMPOOL_DATA_SIZE        0
#define OS_MSGQUEUE_OBJ_MEM         0
#define OS_MSGQUEUE_NUM             1
#define OS_MSGQUEUE_DATA_SIZE       0
#define OS_EVR_INIT                 0
#define OS_EVR_START                0
#define OS_EVR_LEVEL                0x00U
#define OS_EVR_MEMORY_LEVEL         0x81U
#define OS_EVR_KERNEL_LEVEL         0x81U
#define OS_EVR_THREAD_LEVEL         0x85U
#define OS_EVR_WAIT_LEVEL           0x81U
#define OS_EVR_THFLAGS_LEVEL        0x81U
#define OS_EVR_EVFLAGS_LEVEL        0x81U
#define OS_EVR_TIMER_LEVEL          0x81U
#define OS_EVR_MUTEX_LEVEL          0x81U
#define OS_EVR_SEMAPHORE_LEVEL      0x81U
#define OS_EVR_MEMPOOL_LEVEL        0x81U
#define OS_EVR_MSGQUEUE_LEVEL       0x81U
#define OS_EVR_MEMORY               0
#define OS_EVR_KERNEL               0
#define OS_EVR_THREAD               0
#define OS_EVR_WAIT                 0
#define OS_EVR_THFLAGS              0
#define OS_EVR_EVFLAGS              0
#define OS_EVR_TIMER                0
#define OS_EVR_MUTEX                0
#define OS_EVR_SEMAPHORE            0
#define OS_EVR_MEMPOOL              0
#define OS_EVR_MSGQUEUE             0
#define OS_THREAD_LIBSPACE_NUM      4

#endif /* RTX_CONFIG_H_ */
