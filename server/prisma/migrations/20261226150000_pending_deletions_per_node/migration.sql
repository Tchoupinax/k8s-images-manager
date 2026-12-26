-- Old rows name neither a node nor a digest, so they cannot be converted.
DELETE FROM "pending_deletions";

-- DropIndex
DROP INDEX "pending_deletions_repository_tag_key";

-- AlterTable
ALTER TABLE "pending_deletions" ADD COLUMN "node_id" TEXT NOT NULL,
ADD COLUMN "digest" TEXT NOT NULL;

-- CreateIndex
CREATE UNIQUE INDEX "pending_deletions_node_id_repository_tag_digest_key" ON "pending_deletions"("node_id", "repository", "tag", "digest");

-- AddForeignKey
ALTER TABLE "pending_deletions" ADD CONSTRAINT "pending_deletions_node_id_fkey" FOREIGN KEY ("node_id") REFERENCES "nodes"("id") ON DELETE CASCADE ON UPDATE CASCADE;
