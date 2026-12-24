#ifndef FREERTOS_CONFIG_H
#define FREERTOS_CONFIG_H

#include <stdint.h>

/* Cortex-M4 core clock: 24 MHz HXTAL -> PLL x10 (/2 pre-divider) = 120 MHz. */
#define configCPU_CLOCK_HZ                          120000000UL
#define configTICK_RATE_HZ                          ( ( TickType_t ) 1000 )
#define configUSE_PREEMPTION                        1
#define configUSE_IDLE_HOOK                         0
#define configUSE_TICK_HOOK                         0
#define configUSE_DAEMON_TASK_STARTUP_HOOK          0
#define configUSE_TIME_SLICING                      1
#define configUSE_PORT_OPTIMISED_TASK_SELECTION     0
#define configUSE_TICKLESS_IDLE                     0

/* GD32F303VE implements 4 NVIC priority bits. */
#define configPRIO_BITS                             4
#define configKERNEL_INTERRUPT_PRIORITY             ( 15 << 4 )
#define configMAX_SYSCALL_INTERRUPT_PRIORITY        ( 5 << 4 )

/* Small ready-list bucket count keeps host-side list walking bounded and fast. */
#define configMAX_PRIORITIES                        8
#define configMINIMAL_STACK_SIZE                    ( ( configSTACK_DEPTH_TYPE ) 128 )
#define configMAX_TASK_NAME_LEN                     16
#define configTOTAL_HEAP_SIZE                       ( ( size_t ) ( 32 * 1024 ) )

#define configUSE_MUTEXES                           1
#define configUSE_COUNTING_SEMAPHORES               1
#define configQUEUE_REGISTRY_SIZE                   8
#define configUSE_TRACE_FACILITY                    1
#define configRECORD_STACK_HIGH_ADDRESS             1
#define configCHECK_FOR_STACK_OVERFLOW              0
#define configUSE_16_BIT_TICKS                      0
#define configIDLE_SHOULD_YIELD                     1

#define INCLUDE_vTaskDelay                          1
#define INCLUDE_vTaskDelayUntil                     1
#define INCLUDE_vTaskSuspend                        1
#define INCLUDE_vTaskDelete                         1
#define INCLUDE_xTaskGetCurrentTaskHandle           1
#define INCLUDE_xTaskGetSchedulerState              1
#define INCLUDE_uxTaskGetStackHighWaterMark         1
#define INCLUDE_xTaskGetIdleTaskHandle              1
#define INCLUDE_xTaskNotifyGive                     1
#define INCLUDE_ulTaskNotifyTake                    1

/* Map FreeRTOS GCC ARM_CM4F port handlers onto CMSIS/startup vector names. */
#define vPortSVCHandler                             SVC_Handler
#define xPortPendSVHandler                          PendSV_Handler
#define xPortSysTickHandler                         SysTick_Handler

#define configASSERT( x )                           \
    do                                              \
    {                                               \
        if( ( x ) == 0 )                            \
        {                                           \
            portDISABLE_INTERRUPTS();               \
            for( ;; ) { }                           \
        }                                           \
    } while( 0 )

#endif /* FREERTOS_CONFIG_H */
