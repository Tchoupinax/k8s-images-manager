import fastifyRequestContext from "@fastify/request-context";

import { type FastifyInstance } from "fastify";

import type { PrismaClient } from "../prisma/generated/prisma/index.js";
import {
  cleanupPulls,
  runMaintenance,
} from "./maintenance.mts";
import { getStatsHistory, isHistoryRange } from "./stats.mts";
import { logger } from "./tools/logger.mts";
import {
  cleanAllImagesQueued,
  cleanAllTotal,
  collectInventoryMetrics,
  commandsDispatched,
  commandsDispatchedTotal,
  deletionsQueuedTotal,
  httpErrorsTotal,
  prometheus,
  pullAcksReceived,
  pullAcksTotal,
  pullsQueuedTotal,
  registerDurationSeconds,
  registerHeartbeatsTotal,
  registerImagesReported,
  registerNewNodesTotal,
  validationErrorsTotal,
} from "./tools/metrics.mts";

type ImageRecord = Record<string, string>;

type ImageCommand = {
  repository: string;
  tag: string;
};

type ImageDeletion = ImageCommand & { digest: string };

const NONE = "<none>";

function imageKey(repository: string, tag: string): string {
  return `${repository}:${tag}`;
}

function isImageDeletion(value: unknown): value is ImageDeletion {
  const command = value as Partial<Record<keyof ImageDeletion, unknown>> | null;
  return (
    typeof command?.repository === "string" &&
    typeof command.tag === "string" &&
    typeof command.digest === "string"
  );
}

/** Queues one deletion per node that holds the image. Returns the number of unique images. */
async function queueImageDeletions(
  prisma: PrismaClient,
  where: Partial<ImageDeletion>,
): Promise<number> {
  return await prisma.$transaction(async tx => {
    const images = await tx.image.findMany({ where });
    const unique = new Map(
      images.map(({ repository, tag }) => [
        imageKey(repository, tag),
        { repository, tag },
      ]),
    );

    await tx.pendingDeletion.createMany({
      data: images.map(({ nodeId, repository, tag, digest }) => ({
        nodeId,
        repository,
        tag,
        digest,
      })),
      skipDuplicates: true,
    });
    const sameNames = { OR: [...unique.values()] };
    await tx.pendingPullAck.deleteMany({ where: sameNames });
    await tx.pendingPull.deleteMany({ where: sameNames });
    await tx.image.deleteMany({ where });

    return unique.size;
  });
}

function deletionKey({ repository, tag, digest }: ImageDeletion): string {
  return `${imageKey(repository, tag)}@${digest}`;
}

async function recordPullAck(
  prisma: PrismaClient,
  nodeId: string,
  repository: string,
  tag: string,
) {
  const pending = await prisma.pendingPull.findUnique({
    where: { repository_tag: { repository, tag } },
  });
  if (!pending) {
    return;
  }

  await prisma.pendingPullAck.upsert({
    where: {
      nodeId_repository_tag: { nodeId, repository, tag },
    },
    create: { nodeId, repository, tag },
    update: {},
  });
}

export function router(fastify: FastifyInstance) {
  fastify.register(fastifyRequestContext);

  fastify.get("/health", () => "OK");
  fastify.get("/metrics", async (request, reply) => {
    await collectInventoryMetrics(request.server.prisma);
    reply.header("Content-Type", prometheus.contentType);
    return await prometheus.metrics();
  });

  fastify.register(
    function (app) {
      app.post("/register", async (request, reply) => {
        const prisma = request.server.prisma;
        const hostname = request.headers.hostname as string;
        const payload = request.body as Array<ImageRecord>;
        const started = process.hrtime.bigint();

        if (!hostname) {
          validationErrorsTotal.inc({ route: "/api/register" });
          reply.code(400).send({ message: "hostname header is required" });
          return;
        }

        const existing = await prisma.node.findUnique({ where: { hostname } });
        if (!existing) {
          registerNewNodesTotal.inc();
        }

        const node = await prisma.$transaction(async tx => {
          const existing = await tx.node.findUnique({ where: { hostname } });
          const node = existing
            ? await tx.node.update({
                where: { id: existing.id },
                data: { hostname },
              })
            : await tx.node.create({ data: { hostname } });

          await tx.image.deleteMany({ where: { nodeId: node.id } });

          if (payload.length > 0) {
            await tx.image.createMany({
              data: payload.map(img => ({
                nodeId: node.id,
                repository: img.repository ?? "",
                tag: img.tag ?? "",
                digest: img.digest ?? "",
                size: img.size ?? "",
                date: (img as { date?: string }).date ?? new Date().toISOString(),
              })),
            });
          }

          return node;
        });

        const reportedKeys = new Set(
          payload.map(img => imageKey(img.repository ?? "", img.tag ?? "")),
        );
        const pendingPulls = await prisma.pendingPull.findMany();
        for (const pull of pendingPulls) {
          if (reportedKeys.has(imageKey(pull.repository, pull.tag))) {
            await recordPullAck(prisma, node.id, pull.repository, pull.tag);
          }
        }

        await runMaintenance(prisma);

        // The node no longer has these images: their deletion is done.
        const reportedImages = new Set(
          payload.map(img =>
            deletionKey({
              repository: img.repository ?? "",
              tag: img.tag ?? "",
              digest: img.digest ?? "",
            }),
          ),
        );
        const queued = await prisma.pendingDeletion.findMany({
          where: { nodeId: node.id },
        });
        const deletions = queued.filter(d => reportedImages.has(deletionKey(d)));
        await prisma.pendingDeletion.deleteMany({
          where: {
            id: {
              in: queued.filter(d => !deletions.includes(d)).map(d => d.id),
            },
          },
        });

        const [pulls, acks] = await Promise.all([
          prisma.pendingPull.findMany(),
          prisma.pendingPullAck.findMany({
            where: { nodeId: node.id },
          }),
        ]);
        const ackedKeys = new Set(
          acks.map(ack => imageKey(ack.repository, ack.tag)),
        );
        const pullsForNode = pulls.filter(
          p => !ackedKeys.has(imageKey(p.repository, p.tag)),
        );

        registerHeartbeatsTotal.inc({ result: "ok" });
        registerImagesReported.observe(payload.length);
        commandsDispatchedTotal.inc({ type: "delete" }, deletions.length);
        commandsDispatchedTotal.inc({ type: "pull" }, pullsForNode.length);
        commandsDispatched.observe({ type: "delete" }, deletions.length);
        commandsDispatched.observe({ type: "pull" }, pullsForNode.length);
        registerDurationSeconds.observe(
          Number(process.hrtime.bigint() - started) / 1e9,
        );

        reply
          .code(200)
          .header("Content-Type", "application/json; charset=utf-8")
          .send({
            ok: true,
            deletions: deletions.map((d): ImageDeletion => ({
              repository: d.repository,
              tag: d.tag,
              digest: d.digest,
            })),
            pulls: pullsForNode.map((p): ImageCommand => ({
              repository: p.repository,
              tag: p.tag,
            })),
          });
      });

      app.get("/images", async (request, reply) => {
        const prisma = request.server.prisma;
        const images = await prisma.image.findMany({
          select: {
            repository: true,
            tag: true,
            digest: true,
            size: true,
            date: true,
            node: { select: { hostname: true } },
          },
        });

        const flat = images.map(img => ({
          hostname: img.node.hostname,
          repository: img.repository,
          tag: img.tag,
          digest: img.digest,
          size: img.size,
          date: img.date,
        }));

        reply
          .code(200)
          .header("Content-Type", "application/json; charset=utf-8")
          .send(flat);
      });

      app.get("/stats/history", async (request, reply) => {
        const { range = "7d" } = request.query as { range?: string };

        if (!isHistoryRange(range)) {
          validationErrorsTotal.inc({ route: "/api/stats/history" });
          reply.code(400).send({
            message: "range must be one of 24h, 7d, 30d, 90d",
          });
          return;
        }

        const points = await getStatsHistory(request.server.prisma, range);

        reply
          .code(200)
          .header("Content-Type", "application/json; charset=utf-8")
          .send(points);
      });

      app.delete("/images", async (request, reply) => {
        const prisma = request.server.prisma;
        const { repository, tag, digest } = request.query as {
          repository?: string;
          tag?: string;
          digest?: string;
        };

        if (!repository || !tag) {
          validationErrorsTotal.inc({ route: "/api/images" });
          reply.code(400).send({
            message: "repository and tag query parameters are required",
          });
          return;
        }

        // Every untagged image shares the same "<none>" name.
        if (!digest && (repository === NONE || tag === NONE)) {
          validationErrorsTotal.inc({ route: "/api/images" });
          reply.code(400).send({
            message: "digest query parameter is required for an untagged image",
          });
          return;
        }

        await queueImageDeletions(prisma, {
          repository,
          tag,
          ...(digest && { digest }),
        });
        deletionsQueuedTotal.inc({ source: "single" });

        reply.code(200).send({ ok: true });
      });

      app.delete("/images/all", async (request, reply) => {
        const prisma = request.server.prisma;
        const count = await queueImageDeletions(prisma, {});

        cleanAllTotal.inc();
        cleanAllImagesQueued.observe(count);
        deletionsQueuedTotal.inc({ source: "all" }, count);

        reply.code(200).send({ ok: true, count });
      });

      app.post("/images/deletion/ack", async (request, reply) => {
        const prisma = request.server.prisma;
        const hostname = request.headers.hostname;
        const commands: unknown = request.body;
        if (
          typeof hostname !== "string" ||
          !Array.isArray(commands) ||
          !commands.every(isImageDeletion)
        ) {
          validationErrorsTotal.inc({ route: "/api/images/deletion/ack" });
          reply.code(400).send({
            message: "hostname header and a list of deletions are required",
          });
          return;
        }

        for (const { repository, tag, digest } of commands) {
          await prisma.pendingDeletion.deleteMany({
            where: { node: { hostname }, repository, tag, digest },
          });
        }

        reply.code(200).send({ ok: true });
      });

      app.post("/images/pull", async (request, reply) => {
        const prisma = request.server.prisma;
        const { repository, tag } = request.query as {
          repository?: string;
          tag?: string;
        };

        if (!repository || !tag) {
          validationErrorsTotal.inc({ route: "/api/images/pull" });
          reply.code(400).send({
            message: "repository and tag query parameters are required",
          });
          return;
        }

        await prisma.pendingDeletion.deleteMany({
          where: { repository, tag },
        });
        await prisma.pendingPullAck.deleteMany({
          where: { repository, tag },
        });

        await prisma.pendingPull.upsert({
          where: {
            repository_tag: { repository, tag },
          },
          create: { repository, tag },
          update: {},
        });

        pullsQueuedTotal.inc();

        reply.code(200).send({ ok: true });
      });

      app.post("/images/pull/ack", async (request, reply) => {
        const prisma = request.server.prisma;
        const hostname = request.headers.hostname as string;
        if (!hostname) {
          validationErrorsTotal.inc({ route: "/api/images/pull/ack" });
          reply.code(400).send({
            message: "hostname header is required",
          });
          return;
        }

        const payload = request.body;
        const commands = (Array.isArray(payload) ? payload : [payload]) as Array<
          Partial<ImageCommand>
        >;

        const node = await prisma.node.findUnique({ where: { hostname } });
        if (!node) {
          pullAcksTotal.inc({ result: "unknown_node" });
          reply.code(404).send({ message: "unknown node" });
          return;
        }

        let recorded = 0;
        for (const command of commands) {
          const repository = command?.repository;
          const tag = command?.tag;
          if (!repository || !tag) {
            pullAcksTotal.inc({ result: "invalid" });
            continue;
          }
          await recordPullAck(prisma, node.id, repository, tag);
          recorded += 1;
          pullAcksTotal.inc({ result: "ok" });
        }

        pullAcksReceived.observe(recorded);
        await cleanupPulls(prisma);

        reply.code(200).send({ ok: true });
      });
    },
    { prefix: "/api" },
  );

  fastify.setErrorHandler(async (error, _, reply) => {
    console.log("Global error caught", error);
    httpErrorsTotal.inc();
    reply.status(500).send({ msg: "Error" });
  });

  logger.info("Router mounted");
}
