import type { Locale } from "./i18n";

export type DocGroup = "start" | "internals" | "tools" | "other";

export interface DocInfo {
    group: DocGroup;
    title: Record<Locale, string>;
    description: Record<Locale, string>;
}

/*
 * How the repository's docs/ are grouped and named on the site -- the same
 * grouping as docs/README.md, with a Russian title and summary for each, since
 * the pages themselves are English. A file in docs/ that is not listed here
 * still gets a page: it is put under "other" with the title of its first heading.
 */
export const docsManifest: Record<string, DocInfo> = {
    features: {
        group: "start",
        title: { en: "Features", ru: "Возможности" },
        description: {
            en: "Everything the kernel does today, by subsystem.",
            ru: "Всё, что ядро умеет сегодня, по подсистемам.",
        },
    },
    build: {
        group: "start",
        title: { en: "Build", ru: "Сборка" },
        description: {
            en: "How to build nos natively or in Docker, for x86-64 and arm64, with undefined-behaviour checks, plus the disk and system images and BIOS vs. UEFI.",
            ru: "Как собрать nos нативно или в Docker, для x86-64 и arm64, с проверками неопределённого поведения, а также образы дисков и выбор между BIOS и UEFI.",
        },
    },
    run: {
        group: "start",
        title: { en: "Run", ru: "Запуск" },
        description: {
            en: "QEMU on x86-64 (KVM, TCG, OVMF) and arm64 (HVF), Google Cloud.",
            ru: "QEMU на x86-64 (KVM, TCG, OVMF) и arm64 (HVF), Google Cloud.",
        },
    },
    install: {
        group: "start",
        title: { en: "Install", ru: "Установка" },
        description: {
            en: "Putting nos on a server: nos-install writes the release image to a partition, boots it once through the server's own GRUB, and handles updates and rollbacks.",
            ru: "Как поставить nos на сервер: nos-install записывает образ релиза на раздел, один раз загружает его через GRUB сервера и умеет обновлять и откатывать.",
        },
    },
    "real-hardware": {
        group: "start",
        title: { en: "Real hardware", ru: "Реальное железо" },
        description: {
            en: "From a Dell laptop to two AMD EPYC servers running 256 logical CPUs each. Boot notes, 25 Gbit/s networking and Linux and Windows Server guests.",
            ru: "От ноутбука Dell до двух серверов AMD EPYC по 256 логических процессоров. Загрузка nos, сеть 25 Гбит/с и ВМ с Linux и Windows Server.",
        },
    },
    debug: {
        group: "start",
        title: { en: "Debug", ru: "Отладка" },
        description: {
            en: "GDB, and getting a log off a box with no serial port.",
            ru: "GDB и как достать лог с машины без последовательного порта.",
        },
    },
    testing: {
        group: "start",
        title: { en: "Tests and gates", ru: "Тесты и гейты" },
        description: {
            en: "The self-tests that run on every boot, the smoke tests, and the extra tests each subsystem has for problems a quick boot can't catch.",
            ru: "Самотесты, которые идут при каждой загрузке, smoke-тесты и отдельные тесты для каждой подсистемы — на то, что быстрая загрузка не заметит.",
        },
    },
    "kernel-parameters": {
        group: "start",
        title: { en: "Kernel parameters", ru: "Параметры ядра" },
        description: {
            en: "Boot options: smp=, maxcpus=, console=, dhcp=, udpshell=, netconsole=, loglevel= and the rest.",
            ru: "Параметры загрузки: smp=, maxcpus=, console=, dhcp=, udpshell=, netconsole=, loglevel= и остальные.",
        },
    },
    boot: {
        group: "internals",
        title: { en: "Boot", ru: "Загрузка" },
        description: {
            en: "How nos boots on both architectures, from GRUB/Multiboot2 or the Linux Image protocol all the way to boot: complete, and how the other CPUs start.",
            ru: "От GRUB/Multiboot2 и протокола Linux Image до boot: complete на обеих архитектурах и как поднимаются остальные процессоры.",
        },
    },
    paging: {
        group: "internals",
        title: { en: "Paging and memory", ru: "Страничная память" },
        description: {
            en: "How memory works: the early linear map, the real page tables, the page and heap allocators, MMIO, W^X and TLB shootdowns.",
            ru: "Как устроена память: начальное линейное отображение, таблицы страниц, аллокаторы страниц и кучи, MMIO, W^X и TLB shootdown.",
        },
    },
    numa: {
        group: "internals",
        title: { en: "NUMA", ru: "NUMA" },
        description: {
            en: "Machines of several sockets: where the kernel learns which memory is near which CPUs, free pages kept by node, the scheduler's preference, VMs placed on a node, and what it measured on a two-socket server.",
            ru: "Машины с несколькими сокетами: откуда ядро узнаёт, какая память ближе к каким процессорам, свободные страницы по узлам, предпочтение планировщика, ВМ на выбранном узле и замеры на двухсокетном сервере.",
        },
    },
    scheduler: {
        group: "internals",
        title: { en: "Scheduler", ru: "Планировщик" },
        description: {
            en: "Per-CPU run queues, the context switch, preemption, blocking and load balancing.",
            ru: "Очереди задач на каждом CPU, переключение контекста, вытеснение, блокировки и балансировка нагрузки.",
        },
    },
    interrupts: {
        group: "internals",
        title: { en: "Interrupts", ru: "Прерывания" },
        description: {
            en: "How interrupts are routed: IDT and IOAPIC, MSI-X, GICv3 and the ITS, IPIs, NMIs, IRQ balancing and deferred work.",
            ru: "IDT и IOAPIC, MSI-X, GICv3 и ITS, IPI, NMI, балансировка IRQ, отложенная работа.",
        },
    },
    profiler: {
        group: "internals",
        title: { en: "Profiler", ru: "Профилировщик" },
        description: {
            en: "Sampling on a performance counter or the tick, and how to read a profile report.",
            ru: "Сэмплирование по счётчику производительности или по тику и как читать отчёт profile.",
        },
    },
    tls: {
        group: "internals",
        title: { en: "HTTPS", ru: "HTTPS" },
        description: {
            en: "How wget https:// works: rustls without the standard library, certificates, and what it costs.",
            ru: "Как работает wget https://: rustls без стандартной библиотеки, сертификаты и во что это обходится.",
        },
    },
    random: {
        group: "internals",
        title: { en: "Randomness", ru: "Случайные числа" },
        description: {
            en: "The ChaCha20 random pool, where its entropy comes from on each machine, and how much timing jitter is worth.",
            ru: "Пул ChaCha20, источники энтропии, которые находятся на каждой машине, и чего стоит джиттер таймингов.",
        },
    },
    rust: {
        group: "internals",
        title: { en: "Rust in the kernel", ru: "Rust в ядре" },
        description: {
            en: "How the Rust crates are layered, how kernel services reach Rust, the safe types that replace unsafe code, and how to write a driver.",
            ru: "Как устроены крейты, как сервис ядра попадает в Rust, типы вместо unsafe, карта kcore и как написать драйвер.",
        },
    },
    filesystems: {
        group: "internals",
        title: { en: "Filesystems", ru: "Файловые системы" },
        description: {
            en: "The root filesystem and root=, the file API, how the ext2 driver writes data, and how to make and check a root image.",
            ru: "Корневая ФС и root=, файловый API, что и как пишет драйвер ext2, создание и проверка корневого образа.",
        },
    },
    api: {
        group: "internals",
        title: { en: "The host API", ru: "API хоста" },
        description: {
            en: "What nos is managed through by programs: the management bus served over TLS 1.3 to clients let in by their keys, its routes, stream and roles, and the management panel.",
            ru: "Через что nos управляют программы: шина управления по TLS 1.3 для клиентов, пущенных по их ключам, её маршруты, поток и роли, и панель управления.",
        },
    },
    mgmt: {
        group: "internals",
        title: { en: "The management bus", ru: "Шина управления" },
        description: {
            en: "Where the kernel's layers and modules answer by name what the host API asks: providers, methods, descriptors, calls and jobs.",
            ru: "Где слои ядра и модули отвечают по имени на то, что спрашивает API хоста: провайдеры, методы, дескрипторы, вызовы и задачи.",
        },
    },
    modules: {
        group: "internals",
        title: { en: "Loadable modules", ru: "Загружаемые модули" },
        description: {
            en: "Kernel services in Rust, built into .ko files and put into a running kernel with insmod: writing, building, loading.",
            ru: "Сервисы ядра на Rust в виде .ko, загружаемые в работающее ядро через insmod: как написать, собрать и загрузить.",
        },
    },
    netblk: {
        group: "internals",
        title: { en: "netblk", ru: "netblk" },
        description: {
            en: "A module that serves an NVMe disk over UDP with zero copies in both directions, and how it compares with Linux.",
            ru: "NVMe-диск, который модуль раздаёт по UDP без копирования в обе стороны, и сравнение с Linux.",
        },
    },
    sshd: {
        group: "internals",
        title: { en: "sshd", ru: "sshd" },
        description: {
            en: "An SSH server as a module: logging in with an Ed25519 key, starting it at boot from /etc/rc, and which algorithms it supports.",
            ru: "SSH-сервер в модуле: вход по ключу Ed25519, запуск при загрузке из /etc/rc, какие алгоритмы он поддерживает.",
        },
    },
    hypervisor: {
        group: "internals",
        title: { en: "The hypervisor", ru: "Гипервизор" },
        description: {
            en: "A type-1 hypervisor written in Rust and shipped as a loadable module: AMD-V and Intel VT-x, Linux and Windows Server guests.",
            ru: "Гипервизор первого типа на Rust в виде загружаемого модуля: AMD-V и Intel VT-x, гостевые Linux и Windows Server.",
        },
    },
    cluster: {
        group: "internals",
        title: { en: "The cluster", ru: "Кластер" },
        description: {
            en: "One list of a cluster's hosts, their keys and addresses, kept by every host through Raft: making a cluster, inviting a host, removing one.",
            ru: "Общий список хостов кластера, их ключей и адресов, который каждый хост хранит через Raft: как создать кластер, пригласить хост и убрать его.",
        },
    },
    nbs: {
        group: "internals",
        title: { en: "NBS: replicated block storage", ru: "NBS: реплицируемое блочное хранилище" },
        description: {
            en: "Volumes whose every chunk lives on three hosts: the metadata service on Raft, the chunk servers, snapshots, images and clones, and what happens when a host fails.",
            ru: "Тома, каждый чанк которых лежит на трёх хостах: сервис метаданных на Raft, чанк-серверы, снапшоты, образы и клоны, и что происходит, когда хост падает.",
        },
    },
    vnet: {
        group: "internals",
        title: { en: "vnet: networks across hosts", ru: "vnet: сети между хостами" },
        description: {
            en: "Private networks a cluster's VMs share across its hosts: the state kept through Raft, the sealed tunnel between hosts, the cluster's firewalls, public addresses.",
            ru: "Частные сети, общие для ВМ кластера на разных хостах: состояние, которое хранится через Raft, шифрованный туннель между хостами, фаерволы кластера, публичные адреса.",
        },
    },
    "udp-shell": {
        group: "tools",
        title: { en: "UDP remote shell", ru: "Удалённая оболочка по UDP" },
        description: {
            en: "Run shell commands over the network with scripts/udpsh.py.",
            ru: "Команды оболочки по сети через scripts/udpsh.py.",
        },
    },
    netconsole: {
        group: "tools",
        title: { en: "Netconsole", ru: "Netconsole" },
        description: {
            en: "Stream the kernel log over UDP to scripts/netconsole.py.",
            ru: "Лог ядра по UDP в scripts/netconsole.py.",
        },
    },
    "shell-commands": {
        group: "tools",
        title: { en: "Shell commands", ru: "Команды оболочки" },
        description: {
            en: "The full command reference.",
            ru: "Полный справочник команд.",
        },
    },
    "project-layout": {
        group: "tools",
        title: { en: "Project layout", ru: "Структура проекта" },
        description: {
            en: "Where things live in src/.",
            ru: "Где что лежит в src/.",
        },
    },
};

export const docGroups: DocGroup[] = ["start", "internals", "tools", "other"];
